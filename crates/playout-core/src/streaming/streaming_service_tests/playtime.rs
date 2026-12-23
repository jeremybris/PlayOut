//! Play time kept the same on paired computers.

use playout_shared::types::PlaySession;

use super::super::host_client::{PlaytimeAnswer, PlaytimeRequest};
use super::support::*;
use crate::services::library_service::{SyncedLastPlayed, SyncedSession};

/// LibraryService's session parts over a list of games (the counters as LibraryService keeps them).
#[derive(Clone)]
pub(super) struct SessionLibrary {
    pub(super) games: Games,
    sessions: Arc<Mutex<Vec<PlaySession>>>,
    /// The lists of sessions taken from other PCs.
    pub(super) added: Calls<(Vec<SyncedSession>, String)>,
    /// With set_synced_last_played too (the last played relay of the store games a host does not offer).
    recency: bool,
}

/// One more session of this game in its counters.
fn count(g: &mut Game, minutes: i64, started_at: &str) {
    g.playtime_minutes += minutes;
    g.play_count += 1;
    if g.last_played.as_deref().is_none_or(|at| started_at > at) {
        g.last_played = Some(started_at.to_string());
    }
}

impl SessionLibrary {
    fn new(games: Vec<Game>, recency: bool) -> Self {
        SessionLibrary {
            games: games.into(),
            sessions: Arc::default(),
            added: Calls::default(),
            recency,
        }
    }

    pub(super) fn sessions(&self) -> Vec<PlaySession> {
        self.sessions.lock().clone()
    }

    fn session(&self, id: &str) -> Option<PlaySession> {
        self.sessions().into_iter().find(|s| s.id == id)
    }

    /// Every session taken from another PC.
    fn taken(&self) -> Vec<SyncedSession> {
        self.added
            .list()
            .into_iter()
            .flat_map(|(list, _)| list)
            .collect()
    }

    fn add(&self, list: &[SyncedSession], from: &str) -> usize {
        self.added.push((list.to_vec(), from.to_string()));
        let mut added = 0;
        for s in list {
            if self.games.get(&s.game_id).is_none() || self.session(&s.id).is_some() {
                continue;
            }
            self.sessions.lock().push(PlaySession {
                id: s.id.clone(),
                game_id: s.game_id.clone(),
                started_at: s.started_at.clone(),
                ended_at: Some(s.ended_at.clone()),
                minutes: s.minutes,
                from: Some(from.to_string()),
                synced_at: Some(iso(now_ms())),
                store: s.store.clone(),
                unknown: Default::default(),
            });
            self.games
                .edit(&s.game_id, |g| count(g, s.minutes, &s.started_at));
            added += 1;
        }
        added
    }

    fn date(&self, entries: &[SyncedLastPlayed]) -> usize {
        entries
            .iter()
            .filter(|entry| {
                self.games
                    .edit(&entry.id, |g| {
                        if g.last_played
                            .as_deref()
                            .is_some_and(|at| ms(at) >= entry.at_ms)
                        {
                            return false;
                        }
                        g.last_played = Some(iso(entry.at_ms));
                        true
                    })
                    .unwrap_or(false)
            })
            .count()
    }

    fn parts(&self) -> LibraryParts {
        let (sessions, adding, dating) = (self.clone(), self.clone(), self.clone());
        LibraryParts {
            all_sessions: Some(Arc::new(move || sessions.sessions())),
            add_synced_sessions: Some(Arc::new(move |list, from| adding.add(list, from))),
            set_synced_last_played: if self.recency {
                Some(Arc::new(move |entries| dating.date(entries)))
            } else {
                None
            },
            ..Default::default()
        }
    }

    /// A session played on this PC (ended now).
    pub(super) fn play(&self, game_id: &str, minutes: i64) -> PlaySession {
        self.play_from(game_id, minutes, &iso(now_ms() - minutes * 60_000))
    }

    pub(super) fn play_from(&self, game_id: &str, minutes: i64, started_at: &str) -> PlaySession {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let s = PlaySession {
            id: format!("s_test{}", NEXT.fetch_add(1, Ordering::SeqCst)),
            game_id: game_id.to_string(),
            started_at: started_at.to_string(),
            ended_at: Some(iso(now_ms())),
            minutes,
            ..Default::default()
        };
        self.sessions.lock().push(s.clone());
        self.games
            .edit(game_id, |g| count(g, minutes, started_at))
            .unwrap();
        s
    }

    fn minutes(&self, index: usize) -> i64 {
        self.games.at(index).playtime_minutes
    }
}

pub(super) struct Host {
    pub(super) s: Setup,
    pub(super) handlers: Arc<dyn HostHandlers>,
    pub(super) lib: SessionLibrary,
}

impl Host {
    /// What this host answers the client's play time with; Null: nothing (403).
    pub(super) fn playtime(&self, id: &str, body: Value) -> Value {
        js(self.handlers.playtime(&ctx_of(id), &body).unwrap())
    }

    /// The first game it offers.
    pub(super) async fn offered(&self, id: &str) -> Value {
        self.handlers.library(&ctx_of(id)).await.unwrap()[0].clone()
    }
}

pub(super) async fn host(games: Vec<Game>) -> Host {
    host_with(games, |_| {}, None, false).await
}

pub(super) async fn host_with(
    games: Vec<Game>,
    change: impl FnOnce(&mut Settings) + 'static,
    secrets: Option<Arc<dyn SecretsStore>>,
    recency: bool,
) -> Host {
    let lib = SessionLibrary::new(games, recency);
    let (s, handlers) = host_pc(Options {
        games: lib.games.clone(),
        library: lib.parts(),
        secrets,
        settings: patch(change),
        ..Default::default()
    })
    .await;
    Host { s, handlers, lib }
}

pub(super) type Offer = Answer<(), Vec<Value>>;
pub(super) type Exchange = Answer<PlaytimeRequest, Option<PlaytimeAnswer>>;

pub(super) struct Client {
    pub(super) s: Setup,
    pub(super) asked: Calls<PlaytimeRequest>,
    pub(super) lib: SessionLibrary,
}

#[derive(Default)]
pub(super) struct ClientOptions {
    pub(super) settings: Option<Box<dyn FnOnce(&mut Settings)>>,
    pub(super) is_also_client: bool,
    pub(super) recency: bool,
    /// This PC's clock (the service's).
    pub(super) now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// The offer with the host's clock, as an updated host sends it.
pub(super) fn with_clock(offer: &Offer) -> Answer<(), LibraryAt> {
    let offer = offer.clone().unwrap();
    hook(move |()| {
        let games = offer(());
        async move {
            Ok(LibraryAt {
                games: games.await?,
                now: Some(json!(now_ms())),
            })
        }
    })
}

/// A client paired with host-1 that offers `offer` (with its clock, as an updated host does), whose play time
/// exchange goes to `playtime`.
pub(super) async fn client(
    games: Vec<Game>,
    (offer, playtime): (Offer, Exchange),
    options: ClientOptions,
) -> Client {
    let dir = temp_dir();
    let secrets = paired(&dir).await;
    if options.is_also_client {
        also_client(&secrets).await;
    }
    let asked = Calls::<PlaytimeRequest>::default();
    let lib = SessionLibrary::new(games, options.recency);
    let playtime = playtime.map(|exchange| {
        let asked = asked.clone();
        let noted: HookFn<PlaytimeRequest, _> = Arc::new(move |request| {
            asked.push(request.clone());
            exchange(request)
        });
        noted
    });
    let s = setup(Options {
        secrets: Some(secrets),
        games: lib.games.clone(),
        library: lib.parts(),
        playtime_after_game_ms: Some(50),
        settings: options.settings,
        data_dir: Some(dir),
        io: PartialStreamingIo {
            now: options.now,
            ..to_host(Conn {
                library_at: with_clock(&offer),
                library: offer,
                playtime,
                ..Default::default()
            })
        },
        ..Default::default()
    })
    .await;
    s.start().await;
    Client { s, asked, lib }
}

/// The way of the PC `id` to the host `h`.
pub(super) fn via(h: &Host, id: &str) -> (Offer, Exchange) {
    let ctx = ctx_of(id);
    let handlers = h.handlers.clone();
    let offer = hook(with!([handlers, ctx] move |()| {
        with!([handlers, ctx] async move { handlers.library(&ctx).await })
    }));
    let exchange = answers(move |request: PlaytimeRequest| {
        let answer = handlers.playtime(&ctx, &js(&request))?;
        Ok(answer.map(|answer| PlaytimeAnswer {
            took: Some(json!(answer.took)),
            sessions: json!(answer.sessions),
            next: answer.next,
            more: Some(json!(answer.more)),
            now: Some(json!(answer.now)),
            recent: answer.recent.map(|recent| json!(recent)),
        }))
    });
    (offer, exchange)
}

fn wire_session(id: &str, game: &str) -> Value {
    json!({
        "id": id,
        "game": game,
        "startedAt": "2026-11-10T10:00:00.000Z",
        "endedAt": "2026-11-10T10:30:00.000Z",
        "minutes": 30
    })
}

fn session_ids(answer: &Value) -> Vec<String> {
    answer["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

fn portal() -> Game {
    steam("steam:620", "Portal 2")
}

fn released(id: &str, source: &str, title: &str, date: &str) -> Game {
    game(json!({
        "id": id,
        "source": source,
        "title": title,
        "metadata": { "releaseDate": date }
    }))
}

#[test]
fn as_host_takes_the_sessions_of_games_it_offers_once_and_answers_with_its_own_of_the_games_asked_a_page_at_a_time(
) {
    run(async {
        let h = host(vec![
            steam("steam:1", "A"),
            game(json!({ "id": "steam:2", "source": "steam", "title": "B", "hidden": true })),
        ])
        .await;
        let send = json!({
            "sessions": [
                wire_session("s_c1", "steam:1"),
                // Not offered (hidden) or unknown: not the client's to change.
                wire_session("s_c2", "steam:2"),
                wire_session("s_c3", "steam:404"),
                "junk"
            ],
            "now": now_ms()
        });
        let answer = h.playtime("client-1", send.clone());
        assert_has(&answer, json!({ "took": 1 }));
        assert_eq!(answer["sessions"], json!([]));
        assert_has(
            h.lib.games.at(0),
            json!({ "playtimeMinutes": 30, "playCount": 1 }),
        );
        assert_eq!(h.lib.minutes(1), 0);
        // The same again (a repeat): nothing counted twice.
        assert_has(h.playtime("client-1", send), json!({ "took": 0 }));
        assert_has(
            h.lib.games.at(0),
            json!({ "playtimeMinutes": 30, "playCount": 1 }),
        );
        assert_has(h.lib.session("s_c1"), json!({ "from": "client-1" }));

        for _ in 0..501 {
            h.lib.play("steam:1", 1);
        }
        h.lib.play("steam:2", 5); // hidden: never answered
        let first = h.playtime(
            "client-1",
            json!({
                "games": ["steam:1", "steam:2", "steam:404"],
                "after": null,
                "now": now_ms()
            }),
        );
        // Not the client's own session back; the first 500 of this PC's.
        assert_eq!(session_ids(&first).len(), 500);
        assert!(!session_ids(&first).contains(&"s_c1".to_string()));
        assert_eq!(first["more"], true);
        let second = h.playtime(
            "client-1",
            json!({ "games": ["steam:1"], "after": first["next"], "now": now_ms() }),
        );
        assert_eq!(session_ids(&second).len(), 1);
        assert_eq!(second["more"], false);
        assert_has(
            &second["sessions"][0],
            json!({ "game": "steam:1", "minutes": 1 }),
        );
        // Another client gets client-1's session too (passed on).
        let other = h.playtime(
            "client-2",
            json!({ "games": ["steam:1"], "after": null, "now": now_ms() }),
        );
        assert!(session_ids(&other).contains(&"s_c1".to_string()));
    });
}

#[test]
fn as_host_corrects_the_client_s_clock() {
    run(async {
        let h = host(vec![steam("steam:1", "A")]).await;
        let skew = 3_600_000; // the client's clock is an hour ahead
        let mut session = wire_session("s_c1", "steam:1");
        session["startedAt"] = json!("2026-11-10T11:00:00.000Z");
        session["endedAt"] = json!("2026-11-10T11:30:00.000Z");
        h.playtime(
            "client-1",
            json!({ "sessions": [session], "now": now_ms() + skew }),
        );
        let at = ms(&h.lib.sessions()[0].started_at);
        assert!((at - ms("2026-11-10T10:00:00.000Z")).abs() < 5_000);
    });
}

#[test]
fn as_host_nothing_while_off_nor_with_a_pc_that_is_this_pc_s_own_host() {
    run(async {
        let games = || vec![steam("steam:1", "A")];
        let off = host_with(games(), |x| x.streaming.sync_playtime = false, None, false).await;
        let body = json!({ "sessions": [wire_session("s_c1", "steam:1")], "now": now_ms() });
        assert_eq!(off.playtime("client-1", body), Value::Null);
        assert!(off.lib.added.is_empty());
        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let mine = host_with(games(), |_| {}, Some(secrets), false).await;
        assert_eq!(
            mine.playtime("client-1", json!({ "games": ["steam:1"], "now": 1 })),
            Value::Null
        );
    });
}

#[test]
fn both_pcs_end_with_the_union_of_their_sessions_of_the_games_they_share_counted_once_however_often_they_exchange(
) {
    run(async {
        let h = host(vec![
            portal(),
            steam("steam:9", "Celeste"),
            released("gog:hk", "gog", "Hollow Knight", "2017-02-24"),
            released("steam:doom", "steam", "Doom", "2016"),
        ])
        .await;
        let host_portal = h.lib.play_from("steam:620", 60, "2026-11-01T10:00:00.000Z");
        h.lib.play("steam:9", 20); // host-only game: stays on the host
        h.lib.play("gog:hk", 40);
        h.lib.play("steam:doom", 10);
        let mine = vec![
            portal(),
            released("epic:hk", "epic", "Hollow Knight", "2017-02-24"),
            // Same title as the host's, years 1993 and 2016: different games, never exchanged.
            released("gog:doom", "gog", "Doom", "1993"),
            steam("steam:only-here", "Only Here"),
        ];
        let c = client(mine, via(&h, "client-1"), ClientOptions::default()).await;
        c.lib.play_from("steam:620", 15, "2026-11-12T10:00:00.000Z");
        c.lib.play("epic:hk", 5);
        c.lib.play("gog:doom", 7);
        c.lib.play("steam:only-here", 3);
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.minutes(0) == 75).await;
        c.s.service.idle().await;
        until(|| c.lib.minutes(1) == 45).await;
        assert_has(
            c.lib.games.at(0),
            json!({ "playCount": 2, "lastPlayed": "2026-11-12T10:00:00.000Z" }),
        );
        assert_eq!(c.lib.minutes(2), 7);
        assert_eq!(c.lib.minutes(3), 3);
        let both = |minutes: i64| json!({ "playtimeMinutes": minutes, "playCount": 2 });
        assert_has(h.lib.games.at(0), both(75));
        assert_has(h.lib.games.at(2), both(45));
        assert_eq!(h.lib.minutes(3), 10);
        assert_has(c.lib.session(&host_portal.id), json!({ "from": "host-1" }));
        // Again and again: nothing more is counted, and only what is new crosses.
        let calls = c.asked.len();
        c.s.service.refresh_remote_library().await;
        until(|| c.asked.len() > calls).await;
        later(100).await;
        c.s.service.refresh_remote_library().await;
        later(100).await;
        assert_has(c.lib.games.at(0), both(75));
        assert_has(h.lib.games.at(0), both(75));
        let sent = |request: &PlaytimeRequest| request.sessions.as_ref().map_or(0, Vec::len);
        for request in &c.asked.list()[calls..] {
            assert_eq!(sent(request), 0);
        }
        // Every request is bounded.
        for request in &c.asked.list() {
            assert!(sent(request) <= 500);
        }
    });
}

#[test]
fn a_store_s_session_goes_to_the_other_pc_s_copy_of_that_store_naming_the_store_its_total_counts_it_there(
) {
    run(async {
        let hollow_knight =
            |id: &str, source: &str| released(id, source, "Hollow Knight", "2017-02-24");
        let h = host(vec![
            hollow_knight("gog:hk", "gog"),
            hollow_knight("steam:hk", "steam"),
        ])
        .await;
        let host_steam = h.lib.play("steam:hk", 40);
        let host_gog = h.lib.play("gog:hk", 10);
        // The preferred copy here is GOG; the Steam copy reads the account's Steam total.
        let mut preferred = js(hollow_knight("gog:hk2", "gog"));
        preferred["user"] = json!({ "preferredCopy": true });
        let mine = vec![game(preferred), hollow_knight("steam:hk", "steam")];
        let c = client(mine, via(&h, "client-1"), ClientOptions::default()).await;
        let my_steam = c.lib.play("steam:hk", 5);
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.session(&host_steam.id).is_some()).await;
        until(|| h.lib.session(&my_steam.id).is_some()).await;
        c.s.service.idle().await;
        let find = |list: Vec<SyncedSession>, id: &str| list.into_iter().find(|s| s.id == id);
        // The host's Steam session: on this PC's Steam copy, with its store; the GOG one on the preferred copy,
        // without.
        let taken = find(c.lib.taken(), &host_steam.id).unwrap();
        assert_eq!(taken.game_id, "steam:hk");
        assert_eq!(taken.store.as_deref(), Some("steam"));
        let taken = find(c.lib.taken(), &host_gog.id).unwrap();
        assert_eq!(taken.game_id, "gog:hk2");
        assert_eq!(taken.store, None);
        // This PC's Steam session: on the host's Steam copy, with its store.
        let taken = find(h.lib.taken(), &my_steam.id).unwrap();
        assert_eq!(taken.game_id, "steam:hk");
        assert_eq!(taken.store.as_deref(), Some("steam"));
    });
}

fn session_ended(s: &Setup, started_at: &str, ended_at: &str, minutes: i64) {
    emit(
        s,
        PlayOutEventName::SessionEnded,
        json!({
            "gameId": "steam:620",
            "startedAt": started_at,
            "endedAt": ended_at,
            "minutes": minutes
        }),
    );
}

#[test]
fn a_session_played_here_goes_to_the_host_soon_after_the_game_ends_a_stream_of_a_host_game_is_timed_on_the_host_only(
) {
    run(async {
        let h = host(vec![portal()]).await;
        let c = client(
            vec![portal()],
            via(&h, "client-1"),
            ClientOptions::default(),
        )
        .await;
        c.s.service.refresh_remote_library().await;
        c.s.service.idle().await;
        let played = c.lib.play("steam:620", 25);
        let ended_at = played.ended_at.clone().unwrap();
        session_ended(&c.s, &played.started_at, &ended_at, 25);
        until(|| h.lib.minutes(0) == 25).await;
        // Streaming the host's game: the host plays and times it; the client only takes that session.
        h.lib.play("steam:620", 50);
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.minutes(0) == 75).await;
        later(100).await;
        assert_eq!(h.lib.minutes(0), 75);
        let own = c.lib.sessions().iter().filter(|s| s.from.is_none()).count();
        assert_eq!(own, 1);
    });
}

#[test]
fn a_session_from_client_a_reaches_client_b_through_the_host_and_never_goes_back_to_a_as_a_new_one()
{
    run(async {
        let h = host(vec![portal()]).await;
        let a = client(
            vec![portal()],
            via(&h, "client-a"),
            ClientOptions::default(),
        )
        .await;
        let b = client(
            vec![portal()],
            via(&h, "client-b"),
            ClientOptions::default(),
        )
        .await;
        a.lib.play("steam:620", 30);
        a.s.service.refresh_remote_library().await;
        until(|| h.lib.minutes(0) == 30).await;
        b.s.service.refresh_remote_library().await;
        until(|| b.lib.minutes(0) == 30).await;
        b.s.service.refresh_remote_library().await;
        a.s.service.refresh_remote_library().await;
        later(150).await;
        for lib in [&a.lib, &b.lib, &h.lib] {
            assert_has(
                lib.games.at(0),
                json!({ "playtimeMinutes": 30, "playCount": 1 }),
            );
        }
    });
}

#[test]
fn a_game_matched_later_gets_its_whole_history_though_the_cursors_are_past_it() {
    run(async {
        let h = host(vec![portal(), steam("steam:9", "Celeste")]).await;
        h.lib.play("steam:9", 20);
        let c = client(
            vec![portal()],
            via(&h, "client-1"),
            ClientOptions::default(),
        )
        .await;
        h.lib.play("steam:620", 5);
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.minutes(0) == 5).await;
        // Celeste installed here now: its sessions on the host (older than the cursor) come too.
        c.lib.games.push(steam("steam:9", "Celeste"));
        let before = c.asked.len();
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.minutes(1) == 20).await;
        assert!(c.asked.len() > before);
        assert_eq!(c.lib.minutes(0), 5);
    });
}

#[test]
fn as_client_nothing_is_sent_or_taken_while_off_switched_on_it_goes_at_once() {
    run(async {
        let h = host(vec![portal()]).await;
        h.lib.play("steam:620", 10);
        let c = client(
            vec![portal()],
            via(&h, "client-1"),
            ClientOptions {
                settings: patch(|x| x.streaming.sync_playtime = false),
                ..Default::default()
            },
        )
        .await;
        c.s.service.refresh_remote_library().await;
        let now = iso(now_ms());
        session_ended(&c.s, &now, &now, 1);
        later(200).await;
        assert!(c.asked.is_empty());
        assert_eq!(c.lib.minutes(0), 0);
        c.s.settings.set(|x| x.streaming.sync_playtime = true);
        until(|| c.lib.minutes(0) == 10).await;
    });
}

#[test]
fn as_client_an_older_host_no_endpoint_or_one_read_as_null_changes_nothing() {
    run(async {
        let wire = || library_of(vec![js(portal())]);
        let old = client(
            vec![portal()],
            (wire(), answers(|_| Ok(None))),
            ClientOptions::default(),
        )
        .await;
        old.lib.play("steam:620", 10);
        old.s.service.refresh_remote_library().await;
        until(|| old.asked.len() == 1).await;
        later(100).await;
        // It stopped at the first refusal: nothing asked for, nothing taken.
        assert_eq!(old.asked.len(), 1);
        assert_eq!(old.lib.minutes(0), 10);
        assert!(old.lib.added.is_empty());
        let older = client(vec![portal()], (wire(), None), ClientOptions::default()).await;
        older.s.service.refresh_remote_library().await;
        later(100).await;
        assert!(older.lib.added.is_empty());
    });
}

#[test]
fn as_client_nothing_with_a_host_that_is_also_its_client() {
    run(async {
        let nothing = answers(|_| {
            Ok(Some(PlaytimeAnswer {
                took: Some(json!(0)),
                sessions: json!([]),
                next: Value::Null,
                more: Some(json!(false)),
                now: Some(json!(now_ms())),
                recent: None,
            }))
        });
        let c = client(
            vec![portal()],
            (library_of(vec![js(portal())]), nothing),
            ClientOptions {
                is_also_client: true,
                ..Default::default()
            },
        )
        .await;
        c.lib.play("steam:620", 5);
        c.s.service.refresh_remote_library().await;
        later(200).await;
        assert!(c.asked.is_empty());
    });
}
