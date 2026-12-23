//! When a game was last played, on other paired computers: the store games the host does not offer (the last played
//! relay), and the games only the host has.

use super::super::host_client::PlaytimeRequest;
use super::playtime::{client, host, host_with, via, with_clock, Client, ClientOptions, Host};
use super::support::*;

const PLAYED: &str = "2026-11-12T18:00:00.000Z";

// --- when a store game the host does not offer was last played (the last played relay) ---------------------------------

fn store(id: &str) -> Game {
    store_with(id, json!({}))
}

fn store_with(id: &str, over: Value) -> Game {
    let mut fields = json!({ "id": id, "source": id.split(':').next(), "title": id });
    let over = over.as_object().unwrap().clone();
    fields.as_object_mut().unwrap().extend(over);
    game(fields)
}

fn owned_only(id: &str) -> Game {
    owned_with(id, json!({}))
}

fn owned_with(id: &str, over: Value) -> Game {
    let mut fields = json!({ "installed": false, "owned": true });
    fields
        .as_object_mut()
        .unwrap()
        .extend(over.as_object().unwrap().clone());
    store_with(id, fields)
}

/// The games with a last played date.
fn played_of(games: &Games) -> Value {
    games
        .list()
        .into_iter()
        .filter_map(|g| Some((g.id, Value::String(g.last_played?))))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// A refresh and the exchange that follows it.
async fn sync(c: &Client) {
    c.s.service.refresh_remote_library().await;
    c.s.service.idle().await;
}

/// A host of these games that passes the dates on.
async fn relay_host(games: Vec<Game>) -> Host {
    host_with(games, |_| {}, None, true).await
}

async fn relay_client(games: Vec<Game>, h: &Host, id: &str) -> Client {
    let options = ClientOptions {
        recency: true,
        ..Default::default()
    };
    client(games, via(h, id), options).await
}

#[test]
fn another_client_s_play_of_a_game_the_host_lacks_reaches_a_client_that_owns_it_date_only_a_game_only_that_client_has_never_does(
) {
    run(async {
        // The host has no copy of the GOG and Steam games, and only an owned, not installed record of steam:888.
        let h = relay_host(vec![store("steam:620"), owned_only("steam:888")]).await;
        // B has them installed and plays them; steam:55 is B's alone.
        let b = relay_client(
            vec![
                store("gog:777"),
                store("steam:777"),
                store("steam:888"),
                store("steam:55"),
            ],
            &h,
            "client-b",
        )
        .await;
        // A's accounts own them, not installed; its ROM record is no store game.
        let a = relay_client(
            vec![
                owned_only("gog:777"),
                owned_only("steam:777"),
                owned_only("steam:888"),
                game(json!({
                    "id": "rom:snes/z.sfc",
                    "source": "rom",
                    "title": "Z",
                    "installed": false
                })),
            ],
            &h,
            "client-a",
        )
        .await;
        sync(&a).await;
        assert_eq!(played_of(&a.lib.games), json!({}));

        b.lib.play_from("gog:777", 30, "2026-11-18T18:00:00.000Z");
        b.lib.play_from("steam:777", 30, "2026-11-19T18:00:00.000Z");
        b.lib.play_from("steam:888", 30, "2026-11-20T18:00:00.000Z");
        b.lib.play_from("steam:55", 30, "2026-11-21T18:00:00.000Z");
        sync(&b).await;
        sync(&a).await;
        // A's own records are dated by B's play: with `owned` they are in A's Recent row (lib/recent.ts).
        assert_eq!(
            played_of(&a.lib.games),
            json!({
                "gog:777": "2026-11-18T18:00:00.000Z",
                "steam:777": "2026-11-19T18:00:00.000Z",
                "steam:888": "2026-11-20T18:00:00.000Z"
            })
        );
        // The date only: no play time, no play count, no session, here or on the host.
        for g in a.lib.games.list() {
            assert_eq!((g.playtime_minutes, g.play_count), (0, 0), "{}", g.id);
        }
        assert!(a.lib.added.is_empty());
        assert_eq!(h.lib.sessions(), []);
        // The host only passes the dates on: its own records (a game it does not offer) are not the clients' to change.
        assert_eq!(played_of(&h.lib.games), json!({}));
        // A game only B has: no record of it appears on A, no card either.
        assert!(a.lib.games.get("steam:55").is_none());
        let cards = a.s.service.remote_library().await.games;
        let cards: Vec<&str> = cards.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(cards, ["remote:host-1:steam:620"]);
        // Again and again: nothing more changes, and B never gets its own dates back as later ones.
        let all = || js([a.lib.games.list(), b.lib.games.list(), h.lib.games.list()]);
        let before = all();
        sync(&a).await;
        sync(&b).await;
        sync(&a).await;
        assert_eq!(all(), before);
    });
}

#[test]
fn the_host_s_own_play_of_a_game_it_no_longer_has_installed_reaches_the_client_that_owns_it_a_hidden_game_s_never_leaves(
) {
    run(async {
        let played = json!({ "lastPlayed": PLAYED });
        let hidden = json!({ "lastPlayed": PLAYED, "hidden": true });
        let h = relay_host(vec![
            owned_with("steam:888", played.clone()),
            owned_with("steam:889", hidden.clone()),
        ])
        .await;
        let b = relay_client(
            vec![store_with("steam:1", hidden), store_with("steam:2", played)],
            &h,
            "client-b",
        )
        .await;
        let a = relay_client(
            vec![
                owned_only("steam:888"),
                owned_only("steam:889"),
                owned_only("steam:1"),
                owned_only("steam:2"),
            ],
            &h,
            "client-a",
        )
        .await;
        sync(&b).await;
        assert_same(
            b.asked.at(0).recent,
            json!([{ "game": "steam:2", "at": ms(PLAYED) }]),
        );
        sync(&a).await;
        assert_eq!(
            played_of(&a.lib.games),
            json!({ "steam:888": PLAYED, "steam:2": PLAYED })
        );
    });
}

#[test]
fn only_while_both_pcs_sync_play_time() {
    run(async {
        let at = ms(PLAYED);
        let sent = json!({ "recent": [{ "game": "gog:777", "at": at }], "now": now_ms() });
        let off = host_with(
            Vec::new(),
            |x| x.streaming.sync_playtime = false,
            None,
            true,
        )
        .await;
        assert_eq!(off.playtime("client-b", sent.clone()), Value::Null);
        let h = relay_host(Vec::new()).await;
        assert_eq!(h.playtime("client-b", sent)["recent"], json!([]));
        // A client with the switch off neither sends its dates nor takes the others'.
        let a = client(
            vec![
                owned_only("gog:777"),
                store_with("steam:3", json!({ "lastPlayed": PLAYED })),
            ],
            via(&h, "client-a"),
            ClientOptions {
                recency: true,
                settings: patch(|x| x.streaming.sync_playtime = false),
                ..Default::default()
            },
        )
        .await;
        sync(&a).await;
        assert!(a.asked.is_empty());
        assert_eq!(a.lib.games.at(0).last_played, None);
        a.s.settings.set(|x| x.streaming.sync_playtime = true);
        until(|| a.lib.games.at(0).last_played.as_deref() == Some(PLAYED)).await;
        let want = json!({ "recent": [], "want": ["gog:777", "steam:3"], "now": now_ms() });
        assert_same(
            &h.playtime("client-c", want)["recent"],
            json!([{ "game": "gog:777", "at": at }, { "game": "steam:3", "at": at }]),
        );
    });
}

#[test]
fn as_host_tells_a_pc_only_about_the_games_it_names_never_what_else_the_other_pcs_or_the_host_own()
{
    run(async {
        let at = ms(PLAYED);
        // The host's own record of a game it does not offer, and client A's two games.
        let played = json!({ "lastPlayed": PLAYED });
        let h = relay_host(vec![owned_with("steam:888", played.clone())]).await;
        let ask = |id: &str, mut body: Value| {
            body["now"] = json!(now_ms());
            h.playtime(id, body)["recent"].clone()
        };
        ask(
            "client-a",
            json!({ "recent": [{ "game": "steam:55", "at": at }, { "game": "gog:777", "at": at }] }),
        );
        // Naming nothing: told nothing (not the ids and dates of games only another PC has).
        for body in [
            json!({ "recent": [] }),
            json!({ "recent": [], "want": "all" }),
            json!({ "recent": [], "want": ["rom:snes/z.sfc", 7] }),
        ] {
            assert_eq!(ask("client-c", body), json!([]));
        }
        // Named in `want` (a game it owns, played or not), or by a date of its own.
        assert_same(
            ask(
                "client-c",
                json!({ "recent": [], "want": ["gog:777", "gog:404"] }),
            ),
            json!([{ "game": "gog:777", "at": at }]),
        );
        assert_same(
            ask("client-c", json!({ "recent": [], "want": ["steam:888"] })),
            json!([{ "game": "steam:888", "at": at }]),
        );
        assert_same(
            ask(
                "client-d",
                json!({ "recent": [{ "game": "steam:55", "at": at - 3_600_000 }] }),
            ),
            json!([{ "game": "steam:55", "at": at }]),
        );
        // A client asks about its own games: the ones the host does not offer, played here or not.
        let e = relay_client(
            vec![owned_only("gog:777"), store_with("steam:9", played)],
            &h,
            "client-e",
        )
        .await;
        sync(&e).await;
        assert_has(
            e.asked.at(0),
            json!({
                "recent": [{ "game": "steam:9", "at": at }],
                "want": ["gog:777", "steam:9"]
            }),
        );
        assert_eq!(
            played_of(&e.lib.games),
            json!({ "gog:777": PLAYED, "steam:9": PLAYED })
        );
    });
}

/// A client whose clock is off the host's, each request taking a while each way.
struct Skewed {
    c: Client,
    answered: Arc<AtomicUsize>,
}

impl Skewed {
    async fn new(h: &Host, id: &str, game: Game, skew: i64) -> Self {
        let (offer, exchange) = via(h, id);
        let exchange = exchange.unwrap();
        let answered = Arc::new(AtomicUsize::new(0));
        let slow = hook(with!([answered] move |request| {
            with!([exchange, answered] async move {
                later(25).await;
                let answer = exchange(request).await;
                later(25).await;
                answered.fetch_add(1, Ordering::SeqCst);
                answer
            })
        }));
        let options = ClientOptions {
            recency: true,
            now: clock_io(move || now_ms() + skew),
            ..Default::default()
        };
        let c = client(vec![game], (offer, slow), options).await;
        Skewed { c, answered }
    }

    /// A refresh, and its exchange answered and taken.
    async fn sync(&self) {
        let had = self.answered.load(Ordering::SeqCst);
        sync(&self.c).await;
        until(|| self.answered.load(Ordering::SeqCst) > had).await;
        later(20).await;
    }

    fn last_played(&self) -> Option<String> {
        self.c.lib.games.at(0).last_played
    }
}

#[test]
fn a_date_that_went_to_another_pc_and_came_back_is_not_a_later_play_clocks_apart_and_a_slow_network_change_nothing_more(
) {
    run(async {
        let h = relay_host(Vec::new()).await;
        // B (5 s behind) played an hour ago; A (5 s ahead) owns the game, not installed.
        let played = iso(now_ms() - 5000 - 3_600_000);
        let b_game = store_with("gog:777", json!({ "lastPlayed": played }));
        let b = Skewed::new(&h, "client-b", b_game, -5000).await;
        let a = Skewed::new(&h, "client-a", owned_only("gog:777"), 5000).await;
        b.sync().await;
        a.sync().await;
        // On A's clock B's play is 10 s later (within the requests' own timing).
        let on_a = ms(&a.last_played().unwrap());
        assert!((on_a - (ms(&played) + 10_000)).abs() < 1000);
        let all = || {
            let body = json!({ "recent": [], "want": ["gog:777"], "now": now_ms() });
            let told = h.playtime("client-z", body)["recent"].clone();
            json!([js(a.c.lib.games.list()), js(b.c.lib.games.list()), told])
        };
        let before = all();
        for _ in 0..4 {
            b.sync().await;
            a.sync().await;
        }
        // B's own date is still its own play, A's the one it took, and the host's the one B sent first.
        assert_eq!(b.last_played(), Some(played));
        assert_eq!(all(), before);
    });
}

#[test]
fn as_host_a_client_no_longer_listing_a_game_or_no_longer_paired_takes_its_dates_with_it() {
    run(async {
        let at = ms(PLAYED);
        let h = relay_host(Vec::new()).await;
        let told = || {
            let body = json!({ "recent": [], "want": ["gog:1", "gog:2"], "now": now_ms() });
            h.playtime("client-b", body)["recent"].clone()
        };
        let send = |id: &str, recent: Value| {
            h.playtime(id, json!({ "recent": recent, "now": now_ms() }));
        };
        let second = json!([{ "game": "gog:2", "at": at }]);
        send(
            "client-a",
            json!([{ "game": "gog:1", "at": at }, { "game": "gog:2", "at": at }]),
        );
        assert_eq!(told().as_array().unwrap().len(), 2);
        // A hid gog:1: it no longer sends it, and B is no longer told.
        send("client-a", second.clone());
        assert_same(told(), second.clone());
        // A list that is none changes nothing.
        send("client-a", json!("all"));
        assert_same(told(), second.clone());
        // A is removed in Settings.
        h.s.service.remove_client("client-a").await.unwrap();
        assert_eq!(told(), json!([]));
        // The same when a client unpairs itself.
        send("client-c", second.clone());
        assert_same(told(), second);
        h.handlers.unpair(&ctx_of("client-c")).await.unwrap();
        assert_eq!(told(), json!([]));
    });
}

#[test]
fn as_host_puts_the_dates_on_its_own_clock_never_ahead_of_it_and_takes_only_a_store_game_s() {
    run(async {
        let h = relay_host(Vec::new()).await;
        let t = now_ms();
        const HOUR: i64 = 3_600_000;
        // The client's clock runs an hour ahead.
        h.playtime(
            "client-b",
            json!({
                "recent": [
                    { "game": "gog:1", "at": t - 2 * HOUR },
                    // "Now" on its clock, and a date an hour past that: both are now here at the latest.
                    { "game": "gog:2", "at": t + HOUR },
                    { "game": "gog:3", "at": t + 2 * HOUR },
                    // More than a day ahead: a wrong clock, dropped.
                    { "game": "gog:4", "at": t + 30 * HOUR },
                    { "game": "rom:snes/z.sfc", "at": t - HOUR },
                    { "game": "manual:abc", "at": t - HOUR },
                    { "game": "gog:5", "at": "yesterday" },
                    { "game": "gog:6" },
                    "junk"
                ],
                "now": t + HOUR
            }),
        );
        let want = [
            "gog:1",
            "gog:2",
            "gog:3",
            "gog:4",
            "gog:5",
            "gog:6",
            "rom:snes/z.sfc",
        ];
        let body = json!({ "recent": [], "want": want, "now": now_ms() });
        let told: Vec<(String, i64)> = h.playtime("client-a", body)["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| {
                (
                    e["game"].as_str().unwrap().to_string(),
                    e["at"].as_i64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            sorted(told.iter().map(|(game, _)| game.clone())),
            ["gog:1", "gog:2", "gog:3"]
        );
        let at = |game: &str| told.iter().find(|(id, _)| id == game).unwrap().1;
        assert!((at("gog:1") - (t - 3 * HOUR)).abs() < 5000);
        assert!((at("gog:2") - t).abs() < 5000);
        for (game, at) in &told {
            assert!(*at <= now_ms(), "{game}");
        }
        // Not a list, or one too long: nothing is taken and nothing answered.
        for recent in [
            json!("all"),
            json!(vec![json!({ "game": "gog:9", "at": t }); 501]),
        ] {
            let answer = h.playtime("client-b", json!({ "recent": recent, "now": t }));
            assert!(answer.is_object());
            assert_lacks(answer, "recent");
        }
        // The sender never gets its own dates back.
        assert_eq!(
            h.playtime("client-b", json!({ "recent": [], "now": t }))["recent"],
            json!([])
        );
    });
}

#[test]
fn as_client_an_older_host_no_dates_in_its_answer_still_exchanges_the_sessions_and_a_junk_answer_changes_nothing(
) {
    run(async {
        let h = host(vec![store("steam:620")]).await;
        let (offer, older) = via(&h, "client-a");
        let older = older.unwrap();
        // First as an older host answers (no dates at all), then two answers that are no dates of this PC's games.
        let recents = Arc::new(Mutex::new(vec![
            None,
            Some(json!("soon")),
            Some(json!([
                { "game": "rom:snes/z.sfc", "at": 5 },
                { "game": "gog:404", "at": 5 }
            ])),
        ]));
        let asked = Calls::<Vec<Value>>::default();
        let exchange = hook(with!([asked] move |request: PlaytimeRequest| {
            let recent = request.recent.clone();
            let answer = older(request);
            with!([asked, recents] async move {
                let Some(mut answer) = answer.await? else {
                    return Ok(None);
                };
                if let Some(recent) = recent {
                    asked.push(recent);
                    let mut recents = recents.lock();
                    answer.recent = if recents.is_empty() {
                        None
                    } else {
                        recents.remove(0)
                    };
                }
                Ok(Some(answer))
            })
        }));
        let a = client(
            vec![store("steam:620"), owned_only("gog:777")],
            (offer, exchange),
            ClientOptions {
                recency: true,
                ..Default::default()
            },
        )
        .await;
        a.lib.play("steam:620", 10);
        sync(&a).await;
        sync(&a).await;
        sync(&a).await;
        until(|| h.lib.games.at(0).play_count == 1).await;
        // Asked each time, for the game the host does not offer only (it has no date of its own to send yet).
        assert_eq!(js(asked.list()), json!([[], [], []]));
        assert_eq!(a.lib.games.at(1).last_played, None);
        assert_eq!(a.lib.games.len(), 2);
    });
}

// --- when a game only the host has was last played ---------------------------------------------------------------------

const CARD: &str = "remote:host-1:steam:620";
const HOST_PLAYED: &str = "2026-11-20T18:00:00.000Z";

fn portal() -> Game {
    steam("steam:620", "Portal 2")
}

fn portal_played(at: &str) -> Game {
    let mut portal = portal();
    portal.last_played = Some(at.to_string());
    portal
}

/// The host-only card of this id; Null without one.
async fn card(s: &Setup, id: &str) -> Value {
    let games = s.service.remote_library().await.games;
    js(games.iter().find(|g| g.id == id))
}

/// The card is there, without a date.
async fn assert_undated(s: &Setup, id: &str) {
    let card = card(s, id).await;
    assert!(card.is_object());
    assert_lacks(card, "lastPlayed");
}

#[test]
fn the_host_s_own_play_shows_on_the_client_s_card_a_game_the_host_never_played_has_none() {
    run(async {
        let h = host(vec![portal(), steam("steam:9", "Celeste")]).await;
        let c = client(Vec::new(), via(&h, "client-1"), ClientOptions::default()).await;
        c.s.service.refresh_remote_library().await;
        assert_undated(&c.s, CARD).await;
        let played = h.lib.play("steam:620", 40);
        c.s.service.refresh_remote_library().await;
        // The date only: the play time and the play count are the host's.
        assert_has(
            card(&c.s, CARD).await,
            json!({ "lastPlayed": played.started_at, "playtimeMinutes": 0, "playCount": 0 }),
        );
        assert_undated(&c.s, "remote:host-1:steam:9").await;
        // No copy here: no session is taken for it.
        c.s.service.idle().await;
        assert!(c.lib.added.is_empty());
    });
}

#[test]
fn another_client_s_play_reaches_a_client_without_the_game_through_the_host_a_game_only_that_client_has_never_does(
) {
    run(async {
        let h = host(vec![portal()]).await;
        let a = client(
            vec![portal(), steam("steam:77", "Only On A")],
            via(&h, "client-a"),
            ClientOptions::default(),
        )
        .await;
        let b = client(Vec::new(), via(&h, "client-b"), ClientOptions::default()).await;
        a.lib.play_from("steam:620", 30, HOST_PLAYED);
        a.lib.play_from("steam:77", 30, "2026-11-21T18:00:00.000Z");
        a.s.service.refresh_remote_library().await;
        until(|| h.lib.games.at(0).play_count == 1).await;
        a.s.service.idle().await;
        b.s.service.refresh_remote_library().await;
        assert_has(card(&b.s, CARD).await, json!({ "lastPlayed": HOST_PLAYED }));
        // The host has no copy of A's other game: nothing of it is kept on the host or shown on B.
        let kept: Vec<String> = h.lib.sessions().into_iter().map(|s| s.game_id).collect();
        assert_eq!(kept, ["steam:620"]);
        let cards = b.s.service.remote_library().await.games;
        let titles: Vec<&str> = cards.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(titles, ["Portal 2"]);
    });
}

#[test]
fn only_while_both_pcs_sync_play_time_the_switch_turned_on_here_shows_it_at_once() {
    run(async {
        let off = host_with(
            vec![portal_played(HOST_PLAYED)],
            |x| x.streaming.sync_playtime = false,
            None,
            false,
        )
        .await;
        assert_lacks(off.offered("client-1").await, "lastPlayed");
        let mut favorite = portal_played(HOST_PLAYED);
        favorite.favorite = true;
        let h = host(vec![favorite]).await;
        assert_has(
            h.offered("client-1").await,
            json!({ "lastPlayed": HOST_PLAYED, "favorite": true }),
        );
        let c = client(
            Vec::new(),
            via(&h, "client-1"),
            ClientOptions {
                settings: patch(|x| x.streaming.sync_playtime = false),
                ..Default::default()
            },
        )
        .await;
        c.s.service.refresh_remote_library().await;
        assert_undated(&c.s, CARD).await;
        c.s.settings.set(|x| x.streaming.sync_playtime = true);
        assert_has(card(&c.s, CARD).await, json!({ "lastPlayed": HOST_PLAYED }));
        c.s.settings.set(|x| x.streaming.sync_playtime = false);
        assert_undated(&c.s, CARD).await;
    });
}

/// The offer of a host with only this game.
fn offer_of(game: &Game) -> Vec<Value> {
    let mut offered = js(game);
    offered["mediaKinds"] = json!([]);
    vec![offered]
}

/// What a host answers for its library: this offer, with the clock `now` tells.
fn at_clock(
    offer: &[Value],
    now: impl Fn() -> Option<Value> + Send + Sync + 'static,
) -> Answer<(), LibraryAt> {
    let games = offer.to_vec();
    answers(move |()| {
        Ok(LibraryAt {
            games: games.clone(),
            now: now(),
        })
    })
}

fn an_hour_ahead() -> Option<Value> {
    Some(json!(now_ms() + 3_600_000))
}

/// A client that asked a host offering this, over the data folder `dir`.
async fn client_of(dir: &Path, offer: &[Value], library_at: Answer<(), LibraryAt>) -> Setup {
    let s = setup(Options {
        secrets: Some(paired(dir).await),
        data_dir: Some(dir.to_path_buf()),
        io: to_host(Conn {
            library: library_of(offer.to_vec()),
            library_at,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    s.refreshed().await;
    s
}

fn date_of(card: &Value) -> i64 {
    ms(card["lastPlayed"].as_str().unwrap())
}

#[test]
fn is_dated_on_this_pc_s_clock_when_the_host_s_clock_differs_an_older_host_no_clock_shows_none() {
    run(async {
        let offer = offer_of(&portal_played(HOST_PLAYED));
        // The host's clock runs an hour ahead.
        let ahead = client_of(&temp_dir(), &offer, at_clock(&offer, an_hour_ahead)).await;
        let shown = date_of(&card(&ahead, CARD).await);
        assert!((shown - (ms(HOST_PLAYED) - 3_600_000)).abs() < 5000);
        // A host that sends no clock is an older PlayOut: it sends its dates even while its own Sync play time is off,
        // so they are not shown (0.9.5 never showed them either).
        let older = client_of(&temp_dir(), &offer, at_clock(&offer, || None)).await;
        assert_undated(&older, CARD).await;
        let noon = at_clock(&offer, || Some(json!("noon")));
        let junk = client_of(&temp_dir(), &offer, noon).await;
        assert_undated(&junk, CARD).await;
        let no_library_at = client_of(&temp_dir(), &offer, None).await;
        assert_undated(&no_library_at, CARD).await;
    });
}

#[test]
fn a_host_s_date_never_lands_ahead_of_this_pc_s_clock() {
    run(async {
        // Dated 3 hours from now by the host, whose clock agrees with this PC's (a store's own date, a wrong time
        // zone).
        let offer = offer_of(&portal_played(&iso(now_ms() + 3 * 3_600_000)));
        let before = now_ms();
        let agrees = at_clock(&offer, || Some(json!(now_ms())));
        let s = client_of(&temp_dir(), &offer, agrees).await;
        let shown = date_of(&card(&s, CARD).await);
        assert!(shown >= before);
        assert!(shown <= now_ms());
    });
}

#[test]
fn keeps_a_host_s_dates_on_this_pc_s_clock_after_a_restart_away_from_it() {
    /// The card after a restart while the host is away: its last offer comes from disk.
    async fn restarted(offer: &[Value], library_at: Answer<(), LibraryAt>) -> Value {
        let dir = temp_dir();
        let _first = client_of(&dir, offer, library_at).await;
        let saved = under(&dir, "offers/host-1.json");
        until(|| saved.exists()).await;
        let again = setup(Options {
            secrets: Some(paired(&temp_dir()).await),
            data_dir: Some(dir.to_path_buf()),
            io: PartialStreamingIo {
                host_client: clients(Vec::new()),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        again.start().await;
        card(&again, CARD).await
    }

    run(async {
        let offer = offer_of(&portal_played(HOST_PLAYED));
        // Its clock ran an hour ahead: the date is still corrected, not taken as the host wrote it.
        let ahead = restarted(&offer, at_clock(&offer, an_hour_ahead)).await;
        assert_eq!(ahead["remote"]["offline"], true);
        assert!((date_of(&ahead) - (ms(HOST_PLAYED) - 3_600_000)).abs() < 5000);
        // An older host's saved offer (the bare list) still shows no dates.
        let older = restarted(&offer, at_clock(&offer, || None)).await;
        assert!(older.is_object());
        assert_lacks(older, "lastPlayed");
    });
}

/// A client whose stream of the host's Portal 2 is on screen.
struct Streaming {
    s: Setup,
    /// The host's game.
    host: Games,
    /// How often its library was asked for.
    asked: Arc<AtomicUsize>,
    child: MoonlightChild,
}

impl Streaming {
    async fn new(change: impl FnOnce(&mut Settings) + 'static) -> Self {
        let dir = temp_dir();
        let host = Games::from(vec![portal()]);
        let asked = Arc::new(AtomicUsize::new(0));
        let library = answers(with!([host, asked] move |()| {
            asked.fetch_add(1, Ordering::SeqCst);
            Ok(offer_of(&host.at(0)))
        }));
        let child = fake_child();
        let s = setup(Options {
            secrets: Some(paired(&dir).await),
            data_dir: Some(dir),
            playtime_after_game_ms: Some(30),
            settings: patch(change),
            io: PartialStreamingIo {
                create_moonlight: FakeMoonlight::streaming(&child).io(),
                streaming_after_ms: Some(10),
                ..to_host(Conn {
                    library_at: with_clock(&library),
                    library,
                    ..Default::default()
                })
            },
            ..Default::default()
        })
        .await;
        let sessions = s.seen(PlayOutEventName::StreamingSession);
        s.refreshed().await;
        s.service.idle().await;
        s.service.stream_game(CARD, None).await.unwrap();
        until(|| sessions.has_state("streaming")).await;
        Streaming {
            s,
            host,
            asked,
            child,
        }
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

#[test]
fn a_stream_closing_asks_the_host_again_soon_after_the_game_just_streamed_is_the_last_played() {
    run(async {
        const NOW_PLAYED: &str = "2026-11-22T09:00:00.000Z";
        let c = Streaming::new(|_| {}).await;
        // The host started the game and dated it.
        c.host
            .edit("steam:620", |g| {
                g.last_played = Some(NOW_PLAYED.to_string())
            })
            .unwrap();
        let asked = c.asked();
        let libraries = c.s.seen(PlayOutEventName::StreamingLibrary);
        finish(&c.child, 0);
        until(|| c.asked() > asked).await;
        until(|| libraries.any(|l| l["games"][0]["lastPlayed"] == NOW_PLAYED)).await;
    });
}

#[test]
fn a_stream_closing_asks_nothing_while_the_play_time_sync_is_off_here() {
    run(async {
        let c = Streaming::new(|x| x.streaming.sync_playtime = false).await;
        let asked = c.asked();
        finish(&c.child, 0);
        later(150).await;
        assert_eq!(c.asked(), asked);
    });
}
