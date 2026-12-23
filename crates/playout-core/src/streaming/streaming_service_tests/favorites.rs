//! Favourites kept the same on paired computers.

use super::super::host_client::FavoritesAnswer;
use super::support::*;

const T1: &str = "2026-11-10T10:00:00.000Z";
const T2: &str = "2026-11-12T10:00:00.000Z";

/// Tells the listeners apart.
static KEYS: AtomicUsize = AtomicUsize::new(0);

type Listener = Arc<dyn Fn(&str) + Send + Sync>;

/// LibraryService's favourite parts over a list of games: a user toggle (stamped, listeners told) and a synced set.
#[derive(Clone)]
struct FavLibrary {
    games: Games,
    listeners: Arc<Mutex<Vec<(usize, Listener)>>>,
    synced: Calls<(String, bool, i64)>,
}

impl FavLibrary {
    fn new(games: Vec<Game>) -> Self {
        FavLibrary {
            games: games.into(),
            listeners: Arc::default(),
            synced: Calls::default(),
        }
    }

    fn parts(&self) -> LibraryParts {
        let (synced, listeners) = (self.synced.clone(), self.listeners.clone());
        let games = self.games.clone();
        LibraryParts {
            set_synced_favorite: Some(Arc::new(move |id, favorite, at_ms| {
                synced.push((id.to_string(), favorite, at_ms));
                games
                    .edit(id, |g| {
                        g.favorite = favorite;
                        g.favorite_at = (at_ms > 0).then(|| iso(at_ms));
                    })
                    .is_some()
            })),
            on_user_favorite: Some(Arc::new(move |listener| {
                let key = KEYS.fetch_add(1, Ordering::SeqCst);
                listeners.lock().push((key, listener));
                let listeners = listeners.clone();
                Box::new(move || listeners.lock().retain(|(other, _)| *other != key))
            })),
            ..Default::default()
        }
    }

    /// The user's own change.
    fn toggle(&self, id: &str, favorite: bool, at: i64) {
        self.games
            .edit(id, |g| {
                g.favorite = favorite;
                g.favorite_at = Some(iso(at));
            })
            .unwrap();
        let listeners = self.listeners.lock().clone();
        for (_, listener) in listeners {
            listener(id);
        }
    }

    fn favorite(&self, index: usize) -> bool {
        self.games.at(index).favorite
    }

    fn favorite_at(&self, index: usize) -> Option<String> {
        self.games.at(index).favorite_at
    }
}

/// A Steam game that is a favourite since then.
fn favorite(id: &str, title: &str, at: &str) -> Game {
    game(json!({
        "id": id,
        "source": "steam",
        "title": title,
        "favorite": true,
        "favoriteAt": at
    }))
}

async fn host(
    games: Vec<Game>,
    change: impl FnOnce(&mut Settings) + 'static,
    secrets: Option<Arc<dyn SecretsStore>>,
) -> (Setup, Arc<dyn HostHandlers>, FavLibrary) {
    let lib = FavLibrary::new(games);
    let (s, handlers) = host_pc(Options {
        games: lib.games.clone(),
        library: lib.parts(),
        secrets,
        settings: patch(change),
        ..Default::default()
    })
    .await;
    (s, handlers, lib)
}

/// What a host answers this client's favourites with; Null: nothing (403).
fn exchange(handlers: &Arc<dyn HostHandlers>, id: &str, body: Value) -> Value {
    js(handlers.favorites(&ctx_of(id), &body).unwrap())
}

type Asked = Calls<(Vec<Value>, i64)>;
type Offer = Hook<(), anyhow::Result<Vec<Value>>>;
type Exchange = Hook<(Vec<Value>, i64), anyhow::Result<Option<FavoritesAnswer>>>;

/// These games, as they come over the wire.
fn wire(games: Vec<Game>) -> Offer {
    library_of(games.iter().map(|g| js(g)).collect())
}

struct Client {
    s: Setup,
    asked: Asked,
    lib: FavLibrary,
}

/// A client paired with host-1 that offers `offer`, whose favourites exchange goes to `favorites`.
async fn client(games: Vec<Game>, offer: Offer, favorites: Exchange) -> Client {
    client_with(games, offer, favorites, |_| {}, false).await
}

async fn client_with(
    games: Vec<Game>,
    offer: Offer,
    favorites: Exchange,
    change: impl FnOnce(&mut Settings) + 'static,
    is_also_client: bool,
) -> Client {
    let secrets = paired(&temp_dir()).await;
    if is_also_client {
        also_client(&secrets).await;
    }
    let asked = Asked::default();
    let lib = FavLibrary::new(games);
    let favorites = favorites.map(|exchange| {
        let asked = asked.clone();
        let noted: HookFn<_, _> = Arc::new(move |args: (Vec<Value>, i64)| {
            asked.push(args.clone());
            exchange(args)
        });
        noted
    });
    let s = setup(Options {
        secrets: Some(secrets),
        games: lib.games.clone(),
        library: lib.parts(),
        favorites_after_change_ms: Some(50),
        settings: patch(change),
        io: to_host(Conn {
            library: offer,
            favorites,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    s.start().await;
    Client { s, asked, lib }
}

/// The host answers with these favourites.
fn entries(entries: Value) -> Exchange {
    answers(move |_| {
        Ok(Some(FavoritesAnswer {
            entries: entries.clone(),
            now: Some(json!(now_ms())),
        }))
    })
}

/// The way of the client `id` to a hosting PC.
fn via(handlers: &Arc<dyn HostHandlers>, id: &'static str) -> (Offer, Exchange) {
    let offer = hook(with!([handlers] move |()| {
        let handlers = handlers.clone();
        async move { handlers.library(&ctx_of(id)).await }
    }));
    let exchange = answers(with!([handlers] move |(entries, now): (Vec<Value>, i64)| {
        let body = json!({ "entries": entries, "now": now });
        let answer = handlers.favorites(&ctx_of(id), &body)?;
        Ok(answer.map(|answer| FavoritesAnswer {
            entries: json!(answer.entries),
            now: Some(json!(answer.now)),
        }))
    }));
    (offer, exchange)
}

/// The first host-only card.
async fn card(s: &Setup) -> Value {
    js(&s.service.remote_library().await.games[0])
}

#[test]
fn as_host_takes_a_newer_favourite_from_a_client_keeps_its_own_newer_one_and_answers_with_its_favourites(
) {
    run(async {
        let games = vec![
            steam("steam:1", "A"),
            favorite("steam:2", "B", T2),
            game(json!({ "id": "steam:3", "source": "steam", "title": "C", "hidden": true })),
        ];
        let (_s, handlers, lib) = host(games, |_| {}, None).await;
        let answer = exchange(
            &handlers,
            "client-1",
            json!({
                "entries": [
                    { "id": "steam:1", "favorite": true, "at": ms(T1) },
                    // Older than the host's own change: kept.
                    { "id": "steam:2", "favorite": false, "at": ms(T1) },
                    // Not offered (hidden): not the client's to change.
                    { "id": "steam:3", "favorite": true, "at": ms(T2) },
                    { "id": "steam:404", "favorite": true, "at": ms(T2) },
                    "junk"
                ],
                "now": now_ms()
            }),
        );
        // On this PC's clock (the two clocks agree here, to the millisecond or so).
        assert!(lib.favorite(0));
        assert!((ms(&lib.favorite_at(0).unwrap()) - ms(T1)).abs() < 1_000);
        assert!(lib.favorite(1));
        assert_eq!(lib.favorite_at(1).as_deref(), Some(T2));
        assert!(!lib.favorite(2));
        assert_eq!(lib.synced.len(), 1);
        assert_has(
            answer,
            json!({
                "entries": [
                    { "id": "steam:1", "favorite": true },
                    { "id": "steam:2", "favorite": true, "at": ms(T2) }
                ]
            }),
        );
    });
}

#[test]
fn as_host_corrects_the_client_s_clock() {
    run(async {
        let (_s, handlers, lib) = host(vec![steam("steam:1", "A")], |_| {}, None).await;
        let skew = 3_600_000; // the client's clock is an hour ahead
        exchange(
            &handlers,
            "client-1",
            json!({
                "entries": [{ "id": "steam:1", "favorite": true, "at": ms(T2) + skew }],
                "now": now_ms() + skew
            }),
        );
        assert!((ms(&lib.favorite_at(0).unwrap()) - ms(T2)).abs() < 5_000);
    });
}

#[test]
fn as_host_answers_nothing_403_and_takes_nothing_while_off_its_offer_then_carries_no_favourites() {
    run(async {
        let games = vec![steam("steam:1", "A"), favorite("steam:2", "B", T1)];
        let (_s, handlers, lib) = host(games, |x| x.streaming.sync_favorites = false, None).await;
        let body = json!({
            "entries": [{ "id": "steam:1", "favorite": true, "at": ms(T2) }],
            "now": now_ms()
        });
        assert_eq!(exchange(&handlers, "client-1", body), Value::Null);
        assert!(lib.synced.is_empty());
        let offer = handlers.library(&ctx_of("client-1")).await.unwrap();
        let offered = offer.iter().find(|g| g["id"] == "steam:2").unwrap();
        assert_has(offered, json!({ "favorite": false }));
        assert_lacks(offered, "favoriteAt");
    });
}

#[test]
fn as_host_nothing_with_a_pc_that_is_this_pc_s_own_host() {
    run(async {
        let secrets = paired_secrets(&temp_dir(), &[("client-1", "192.168.1.30")]).await;
        let (_s, handlers, _) = host(vec![steam("steam:1", "A")], |_| {}, Some(secrets)).await;
        let body = json!({ "entries": [], "now": now_ms() });
        assert_eq!(exchange(&handlers, "client-1", body), Value::Null);
    });
}

#[test]
fn as_client_takes_the_host_s_newer_favourite_for_a_game_both_have_without_stamping_or_sending_it_back(
) {
    run(async {
        let c = client(
            vec![steam("steam:620", "Portal 2")],
            wire(vec![favorite("steam:620", "Portal 2", T1)]),
            entries(json!([{ "id": "steam:620", "favorite": true, "at": ms(T1) }])),
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| c.lib.favorite(0)).await;
        assert_eq!(c.lib.favorite_at(0).as_deref(), Some(T1));
        // Nothing to propose: this PC's copy had no change.
        assert!(c.asked.at(0).0.is_empty());
        // Taking it was no change of the user's: no exchange follows the pause.
        later(200).await;
        assert_eq!(c.asked.len(), 1);
        assert_eq!(c.lib.synced.len(), 1);
    });
}

#[test]
fn as_client_a_favourite_changed_here_goes_to_the_host_after_the_pause_on_one_host_copy() {
    run(async {
        let released = |id: &str, source: &str, title: &str, date: &str| {
            game(json!({
                "id": id,
                "source": source,
                "title": title,
                "metadata": { "releaseDate": date }
            }))
        };
        let hollow_knight =
            |id: &str, source: &str| released(id, source, "Hollow Knight", "2017-02-24");
        // Same title as a host game, years 1993 and 2016: different games, never proposed.
        let mut doom = released("gog:doom", "gog", "Doom", "1993");
        doom.favorite = true;
        doom.favorite_at = Some(T2.to_string());
        let c = client(
            vec![hollow_knight("epic:hk", "epic"), doom],
            wire(vec![
                hollow_knight("steam:1", "steam"),
                hollow_knight("gog:1", "gog"),
                released("steam:9", "steam", "Doom", "2016"),
            ]),
            entries(json!([])),
        )
        .await;
        c.s.service.refresh_remote_library().await;
        until(|| c.asked.len() == 1).await;
        assert!(c.asked.at(0).0.is_empty());
        let at = now_ms();
        c.lib.toggle("epic:hk", true, at);
        c.lib.toggle("epic:hk", false, at + 1);
        c.lib.toggle("epic:hk", true, at + 2);
        assert_eq!(c.asked.len(), 1);
        until(|| c.asked.len() == 2).await;
        assert_same(
            c.asked.at(1).0,
            json!([{ "id": "steam:1", "favorite": true, "at": at + 2 }]),
        );
        later(200).await;
        assert_eq!(c.asked.len(), 2);
    });
}

#[test]
fn a_favourite_of_a_host_only_game_made_on_the_client_is_set_on_the_host_and_shows_on_its_card() {
    run(async {
        let (_h, handlers, hosts) = host(vec![steam("steam:9", "Celeste")], |_| {}, None).await;
        let (offer, exchange) = via(&handlers, "client-1");
        let c = client(Vec::new(), offer, exchange).await;
        let s = &c.s;
        const CARD: &str = "remote:host-1:steam:9";
        s.service.refresh_remote_library().await;
        assert_has(card(s).await, json!({ "id": CARD, "favorite": false }));
        let shown = s.seen(PlayOutEventName::StreamingLibrary);
        s.service.set_remote_favorite(CARD, true).await.unwrap();
        assert!(hosts.favorite(0));
        assert!(hosts.favorite_at(0).is_some_and(|at| !at.is_empty()));
        assert_has(
            c.asked.last().unwrap().0,
            json!([{ "id": "steam:9", "favorite": true }]),
        );
        assert_has(card(s).await, json!({ "favorite": true }));
        assert_has(
            &shown.last().unwrap()["games"][0],
            json!({ "favorite": true }),
        );
        // The next refresh brings the same from the host's offer.
        s.service.refresh_remote_library().await;
        assert_has(card(s).await, json!({ "favorite": true }));
        // A later change (an exact tie on the clock goes to the host, which a person can't make by toggling).
        later(5).await;
        s.service.set_remote_favorite(CARD, false).await.unwrap();
        assert!(!hosts.favorite(0));
        assert_has(card(s).await, json!({ "favorite": false }));
    });
}

#[test]
fn a_change_on_client_a_reaches_the_host_then_client_b() {
    run(async {
        let portal = || vec![steam("steam:620", "Portal 2")];
        let (_h, handlers, hosts) = host(portal(), |_| {}, None).await;
        let (offer, exchange) = via(&handlers, "client-a");
        let a = client(portal(), offer, exchange).await;
        let (offer, exchange) = via(&handlers, "client-b");
        let b = client(portal(), offer, exchange).await;
        a.s.service.refresh_remote_library().await;
        b.s.service.refresh_remote_library().await;
        a.lib.toggle("steam:620", true, now_ms());
        until(|| hosts.favorite(0)).await;
        b.s.service.refresh_remote_library().await;
        until(|| b.lib.favorite(0)).await;
        // B unfavourites it later: the host and then A follow.
        b.lib.toggle("steam:620", false, now_ms() + 10);
        until(|| !hosts.favorite(0)).await;
        a.s.service.refresh_remote_library().await;
        until(|| !a.lib.favorite(0)).await;
    });
}

#[test]
fn as_client_nothing_is_sent_or_taken_while_off_and_host_only_cards_show_no_favourite_switched_on_it_goes_at_once(
) {
    run(async {
        const CARD: &str = "remote:host-1:steam:9";
        let mut celeste = steam("steam:9", "Celeste");
        celeste.favorite = true;
        let c = client_with(
            vec![steam("steam:620", "Portal 2")],
            wire(vec![favorite("steam:620", "Portal 2", T1), celeste]),
            entries(json!([
                { "id": "steam:620", "favorite": true, "at": ms(T1) },
                { "id": "steam:9", "favorite": true, "at": 0 }
            ])),
            |x| x.streaming.sync_favorites = false,
            false,
        )
        .await;
        let s = &c.s;
        s.service.refresh_remote_library().await;
        later(200).await;
        assert!(c.asked.is_empty());
        assert!(!c.lib.favorite(0));
        assert_has(card(s).await, json!({ "id": CARD, "favorite": false }));
        assert_fails(
            s.service.set_remote_favorite(CARD, true).await,
            "Sync favourites",
        );
        s.settings.set(|x| x.streaming.sync_favorites = true);
        until(|| !c.asked.is_empty()).await;
        until(|| c.lib.favorite(0)).await;
        assert_has(card(s).await, json!({ "favorite": true }));
    });
}

#[test]
fn as_client_an_older_host_no_favourites_endpoint_or_one_read_as_null_changes_nothing() {
    run(async {
        const CARD: &str = "remote:host-1:steam:9";
        let offer = || {
            wire(vec![
                steam("steam:620", "Portal 2"),
                steam("steam:9", "Celeste"),
            ])
        };
        let old = client(
            vec![favorite("steam:620", "Portal 2", T2)],
            offer(),
            answers(|_| Ok(None)),
        )
        .await;
        old.s.service.refresh_remote_library().await;
        until(|| old.asked.len() == 1).await;
        assert!(old.lib.favorite(0));
        assert_fails(
            old.s.service.set_remote_favorite(CARD, true).await,
            "does not sync favourites",
        );
        let older = client(Vec::new(), offer(), None).await;
        older.s.service.refresh_remote_library().await;
        assert!(older
            .s
            .service
            .set_remote_favorite(CARD, true)
            .await
            .is_err());
    });
}

#[test]
fn as_client_nothing_with_a_host_that_is_also_its_client() {
    run(async {
        let c = client_with(
            vec![steam("steam:620", "Portal 2")],
            library_of(Vec::new()),
            entries(json!([])),
            |_| {},
            true,
        )
        .await;
        c.s.service.refresh_remote_library().await;
        c.lib.toggle("steam:620", true, now_ms());
        later(200).await;
        assert!(c.asked.is_empty());
    });
}
