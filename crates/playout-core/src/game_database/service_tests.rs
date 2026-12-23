//! Port of `src/main/game-database/service.test.ts`.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::game_database::{
    encode_game_db_csv, game_db_shard_path, GameDbRow, GAME_DB_MAX_ROWS_PER_REQUEST,
};
use playout_shared::types::{Game, GameDatabaseSettings, Settings};
use serde_json::{json, Value};
use tempfile::TempDir;

use super::files::{date_parse_ms, SentResult};
use super::service::{
    contributable, steam_alias_of, GameDatabaseDeps, GameDatabaseLibrary, GameDatabaseRelay,
    GameDatabaseService, GameDatabaseSettingsSource, GameDbFetch, GameDbRequest, GameDbResponse,
    FLUSH_RETRY_MS, SHARD_MAX_AGE_MS, SHARD_RETRY_MS,
};
use crate::logger::Logger;

const BASE: &str = "https://raw.test/db/";
const RELAY: &str = "https://relay.test";

fn row(key: &str) -> GameDbRow {
    GameDbRow {
        key: key.to_string(),
        title: "Portal 2".to_string(),
        platform: "pc".to_string(),
        release_date: "2011-04-18".to_string(),
        genres: vec!["Puzzle".to_string()],
        tags: vec!["Co-op".to_string()],
        developers: vec!["Valve".to_string()],
        publishers: vec!["Valve".to_string()],
        local_players: Some(2.0),
        steam_app_id: None,
    }
}

fn game(overrides: Value) -> Game {
    let mut base = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": { "releaseDate": "2011-04-18", "developers": ["Valve"], "genres": ["Puzzle"] },
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
        for (key, value) in overrides {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

/// A game a paired host offers (TS cast `{ hostId: 'h' }` to the type; here the record is whole).
fn remote() -> Value {
    json!({
        "hostId": "h",
        "hostName": "Host",
        "hostGameId": "steam:620",
        "streamable": true,
        "downloadable": false
    })
}

#[derive(Debug, Clone)]
struct Call {
    url: String,
    method: String,
    headers: IndexMap<String, String>,
    body: Option<Value>,
}

type Handler = Arc<dyn Fn(&Call) -> GameDbResponse + Send + Sync>;

struct TestLibrary(Arc<Mutex<IndexMap<String, Game>>>);

impl GameDatabaseLibrary for TestLibrary {
    fn games(&self) -> Vec<Game> {
        self.0.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().get(id).cloned()
    }
}

struct TestSettings(Arc<Mutex<Settings>>);

impl GameDatabaseSettingsSource for TestSettings {
    fn get(&self) -> Settings {
        self.0.lock().clone()
    }
}

struct TestRelay(Arc<Mutex<String>>);

impl GameDatabaseRelay for TestRelay {
    fn relay_endpoint(&self) -> String {
        self.0.lock().clone()
    }

    fn install_id(&self) -> String {
        "client1234".to_string()
    }
}

/// What `beforeEach` set up, and `afterEach` took down (`finish`).
struct Ctx {
    dir: TempDir,
    settings: Arc<Mutex<Settings>>,
    games: Arc<Mutex<IndexMap<String, Game>>>,
    calls: Arc<Mutex<Vec<Call>>>,
    handler: Arc<Mutex<Handler>>,
    now: Arc<AtomicI64>,
    relay_url: Arc<Mutex<String>>,
    service: Mutex<Option<GameDatabaseService>>,
}

impl Ctx {
    fn new() -> Self {
        Ctx {
            dir: tempfile::Builder::new()
                .prefix("playout-gamedb-")
                .tempdir()
                .expect("a temp dir"),
            settings: Arc::new(Mutex::new(default_settings())),
            games: Arc::new(Mutex::new(IndexMap::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(Mutex::new(cdn(Vec::new()))),
            now: Arc::new(AtomicI64::new(
                date_parse_ms("2026-11-24T12:00:00.000Z").expect("a date"),
            )),
            relay_url: Arc::new(Mutex::new(RELAY.to_string())),
            service: Mutex::new(None),
        }
    }

    fn fake_fetch(&self) -> GameDbFetch {
        let calls = self.calls.clone();
        let handler = self.handler.clone();
        Arc::new(move |request: GameDbRequest| {
            let call = Call {
                url: request.url,
                method: request.method.to_string(),
                headers: request.headers,
                body: request
                    .body
                    .as_deref()
                    .map(|body| serde_json::from_str(body).expect("a JSON body")),
            };
            calls.lock().push(call.clone());
            let handler = handler.lock().clone();
            async move { Ok(handler(&call)) }.boxed()
        })
    }

    fn create(&self) -> GameDatabaseService {
        let now = self.now.clone();
        let service = GameDatabaseService::new(GameDatabaseDeps {
            dir: self.dir.path().to_path_buf(),
            library: Arc::new(TestLibrary(self.games.clone())),
            settings: Arc::new(TestSettings(self.settings.clone())),
            relay: Arc::new(TestRelay(self.relay_url.clone())),
            app_version: "1.2.3".to_string(),
            log: Logger::silent(),
            fetch: Some(self.fake_fetch()),
            now: Some(Arc::new(move || now.load(Ordering::SeqCst))),
            raw_base: Some(BASE.to_string()),
            debounce_ms: Some(0),
            lookup_timeout_ms: Some(2000),
        });
        *self.service.lock() = Some(service.clone());
        service
    }

    fn set_handler(&self, handler: Handler) {
        *self.handler.lock() = handler;
    }

    fn set_game(&self, game: Game) {
        self.games.lock().insert(game.id.clone(), game);
    }

    fn game_ids(&self) -> Vec<String> {
        self.games.lock().keys().cloned().collect()
    }

    fn advance(&self, ms: i64) {
        self.now.fetch_add(ms, Ordering::SeqCst);
    }

    fn set_relay(&self, url: &str) {
        *self.relay_url.lock() = url.to_string();
    }

    fn set_database(&self, enabled: bool, contribute: bool) {
        self.settings.lock().scrapers.game_database = GameDatabaseSettings {
            enabled,
            contribute,
        };
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn posts(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method == "POST")
            .collect()
    }

    async fn finish(self) {
        let service = self.service.lock().take();
        if let Some(service) = service {
            service.dispose().await;
        }
    }
}

/// A raw CDN serving these shards (path -> rows), with ETags.
fn cdn(shards: Vec<(String, Vec<GameDbRow>)>) -> Handler {
    Arc::new(move |call: &Call| {
        let path = call.url.strip_prefix(BASE).unwrap_or(&call.url);
        let Some((_, rows)) = shards.iter().find(|(p, _)| p == path) else {
            return GameDbResponse::new(404, "404: Not Found");
        };
        let etag = format!("\"{path}-{}\"", rows.len());
        if call.headers.get("If-None-Match") == Some(&etag) {
            return GameDbResponse::empty(304);
        }
        GameDbResponse::new(200, encode_game_db_csv(rows)).with_header("etag", &etag)
    })
}

/// The keys of the rows a /contribute request carries.
fn row_keys(call: &Call) -> Vec<String> {
    call.body
        .as_ref()
        .and_then(|body| body.get("rows"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.get("key").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|v| v.to_string()).collect()
}

// --- steamAliasOf and contributable -------------------------------------------------------------------

#[test]
fn finds_a_non_steam_pc_game_by_the_steam_app_its_tags_or_a_scraper_matched() {
    assert_eq!(steam_alias_of(&game(json!({}))), None);
    let gog = |metadata: Value| {
        game(json!({ "id": "gog:1", "source": "gog", "externalId": "1", "metadata": metadata }))
    };
    assert_eq!(steam_alias_of(&gog(json!({}))), None);
    assert_eq!(
        steam_alias_of(&gog(json!({ "steamTags": { "tags": [], "appId": 620 } }))),
        Some(620)
    );
    assert_eq!(
        steam_alias_of(&gog(json!({ "sources": { "steam": "400" } }))),
        Some(400)
    );
    assert_eq!(
        steam_alias_of(&game(json!({
            "source": "rom",
            "externalId": "snes/x.sfc",
            "metadata": { "sources": { "steam": "1" } }
        }))),
        None
    );
}

#[test]
fn takes_only_this_pc_own_scraped_games_with_facts() {
    assert!(contributable(&game(json!({}))));
    assert!(!contributable(&game(json!({ "remote": remote() }))));
    assert!(!contributable(&game(json!({
        "source": "manual",
        "externalId": "c:\\x\\x.exe",
        "exePath": "C:\\X\\x.exe"
    }))));
    assert!(!contributable(&game(json!({
        "source": "rom",
        "platformId": "n64",
        "externalId": "Recompilations/n64:mm"
    }))));
    assert!(!contributable(&game(
        json!({ "extra": { "recompAdded": "mm" } })
    )));
    assert!(!contributable(&game(json!({ "metadata": {} }))));
}

// --- reading the database -----------------------------------------------------------------------------

#[tokio::test]
async fn treats_a_missing_repository_as_an_empty_database() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    let db = ctx.create();
    db.start().await.expect("started");
    db.prefetch().await;
    assert_eq!(db.lookup(&game(json!({}))).await, None);
    let urls: Vec<String> = ctx.calls().into_iter().map(|c| c.url).collect();
    assert!(urls.contains(&format!("{BASE}{}", game_db_shard_path("steam-620"))));
    ctx.finish().await;
}

#[tokio::test]
async fn finds_a_game_by_its_key_then_asks_again_only_when_the_shard_is_older_than_6_hours() {
    let ctx = Ctx::new();
    let path = game_db_shard_path("steam-620");
    ctx.set_handler(cdn(vec![(path.clone(), vec![row("steam-620")])]));
    let db = ctx.create();
    db.load().await.expect("loaded");
    let found = db.lookup(&game(json!({}))).await.expect("a match");
    assert_eq!(found.key, "steam-620");
    assert!(!found.alias);
    assert_eq!(found.row.developers, strings(&["Valve"]));
    assert_eq!(
        db.lookup_cached(&game(json!({}))).map(|m| m.key),
        Some("steam-620".to_string())
    );
    assert_eq!(ctx.calls().len(), 1);
    db.lookup(&game(json!({}))).await;
    assert_eq!(ctx.calls().len(), 1);
    ctx.advance(SHARD_MAX_AGE_MS + 1);
    db.lookup(&game(json!({}))).await;
    assert_eq!(ctx.calls().len(), 2);
    // Asked with the cached ETag: the 304 keeps the cached rows.
    assert_eq!(
        ctx.calls()[1].headers.get("If-None-Match"),
        Some(&format!("\"{path}-1\""))
    );
    assert_eq!(
        db.lookup_cached(&game(json!({}))).map(|m| m.key),
        Some("steam-620".to_string())
    );
    ctx.finish().await;
}

#[tokio::test]
async fn keeps_the_cached_shard_when_a_download_fails_and_reads_it_back_after_a_restart() {
    let ctx = Ctx::new();
    let path = game_db_shard_path("steam-620");
    ctx.set_handler(cdn(vec![(path.clone(), vec![row("steam-620")])]));
    let first = ctx.create();
    first.lookup(&game(json!({}))).await;
    first.dispose().await;
    ctx.set_handler(Arc::new(|_call: &Call| GameDbResponse::new(500, "oops")));
    ctx.advance(SHARD_MAX_AGE_MS + 1);
    let second = ctx.create();
    second.load().await.expect("loaded");
    // From the copy on disk at once, before anything is downloaded.
    assert_eq!(
        second.lookup_cached(&game(json!({}))).map(|m| m.key),
        Some("steam-620".to_string())
    );
    assert!(second.lookup(&game(json!({}))).await.is_some());
    assert_eq!(
        ctx.calls().last().map(|c| c.url.clone()),
        Some(format!("{BASE}{path}"))
    );
    // A failed shard is not asked again right away.
    let count = ctx.calls().len();
    second.lookup(&game(json!({}))).await;
    assert_eq!(ctx.calls().len(), count);
    ctx.advance(SHARD_RETRY_MS + 1);
    second.lookup(&game(json!({}))).await;
    assert_eq!(ctx.calls().len(), count + 1);
    ctx.finish().await;
}

#[tokio::test]
async fn finds_a_gog_copy_through_its_steam_app_row() {
    let ctx = Ctx::new();
    ctx.set_handler(cdn(vec![(
        game_db_shard_path("steam-620"),
        vec![row("steam-620")],
    )]));
    let gog = json!({
        "id": "gog:1",
        "source": "gog",
        "externalId": "1",
        "metadata": { "sources": { "steam": "620" } }
    });
    let db = ctx.create();
    let found = db.lookup(&game(gog.clone())).await.expect("a match");
    assert_eq!(found.key, "steam-620");
    assert!(found.alias);
    let mut remote_gog = gog;
    remote_gog["remote"] = remote();
    assert_eq!(db.lookup(&game(remote_gog)).await, None);
    ctx.finish().await;
}

#[tokio::test]
async fn refuses_a_shard_that_is_too_large() {
    let ctx = Ctx::new();
    ctx.set_handler(Arc::new(|_call: &Call| {
        GameDbResponse::new(200, "key\n")
            .with_header("content-length", &(9 * 1024 * 1024).to_string())
    }));
    let db = ctx.create();
    assert_eq!(db.lookup(&game(json!({}))).await, None);
    ctx.finish().await;
}

#[tokio::test]
async fn downloads_nothing_while_the_database_is_switched_off() {
    let ctx = Ctx::new();
    ctx.settings.lock().scrapers.game_database.enabled = false;
    ctx.set_game(game(json!({})));
    let db = ctx.create();
    db.prefetch().await;
    assert_eq!(ctx.calls().len(), 0);
    ctx.finish().await;
}

// --- contributing -------------------------------------------------------------------------------------

/// A relay answering /contribute with `answer(keys)` (and a CDN without shards for everything else).
fn contribute_answer(
    answer: impl Fn(&[String]) -> Value + Send + Sync + 'static,
    status: u16,
) -> Handler {
    let empty = cdn(Vec::new());
    Arc::new(move |call: &Call| {
        if !call.url.starts_with(RELAY) {
            return empty(call);
        }
        let keys = row_keys(call);
        GameDbResponse::new(status, answer(&keys).to_string())
            .with_header("content-type", "application/json")
    })
}

#[tokio::test]
async fn sends_a_game_the_database_lacks_once_built_from_the_stored_record_and_finds_it_locally_after(
) {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_handler(contribute_answer(
        |keys| json!({ "ok": true, "added": keys, "present": [], "refused": [] }),
        200,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    db.lookup(&game(json!({}))).await;
    db.note_scraped("steam:620");
    assert_eq!(db.queued(), strings(&["steam-620"]));
    db.flush().await;
    let post = ctx.posts().into_iter().next().expect("a POST");
    assert_eq!(post.url, format!("{RELAY}/contribute"));
    let body = post.body.expect("a body");
    assert_eq!(body["clientId"], json!("client1234"));
    assert_eq!(body["appVersion"], json!("1.2.3"));
    let rows = body["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["key"], json!("steam-620"));
    assert_eq!(rows[0]["title"], json!("Portal 2"));
    assert_eq!(rows[0]["developers"], json!(["Valve"]));
    assert_eq!(rows[0]["steamAppId"], json!(620));
    assert_eq!(db.sent_result("steam-620"), Some(SentResult::Added));
    assert_eq!(db.queued(), Vec::<String>::new());
    assert_eq!(
        db.lookup_cached(&game(json!({}))).map(|m| m.key),
        Some("steam-620".to_string())
    );
    // Never twice.
    db.note_scraped("steam:620");
    assert_eq!(db.queued(), Vec::<String>::new());
    ctx.finish().await;
}

#[tokio::test]
async fn never_sends_the_user_edits_the_row_is_the_scraped_record() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({
        "user": { "metadataEdits": { "developers": ["Someone Else"] }, "titleOverride": "Mine" }
    })));
    ctx.set_handler(contribute_answer(
        |keys| json!({ "ok": true, "added": keys }),
        200,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    db.note_scraped("steam:620");
    db.flush().await;
    let post = ctx.posts().into_iter().next().expect("a POST");
    let sent = post.body.expect("a body")["rows"][0].clone();
    assert_eq!(sent["developers"], json!(["Valve"]));
    assert_eq!(sent["title"], json!("Portal 2"));
    ctx.finish().await;
}

#[tokio::test]
async fn queues_nothing_when_contributing_is_off_or_the_database_is_off_or_the_game_is_in_it() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_handler(cdn(vec![(
        game_db_shard_path("steam-620"),
        vec![row("steam-620")],
    )]));
    let db = ctx.create();
    db.load().await.expect("loaded");
    ctx.settings.lock().scrapers.game_database.contribute = false;
    db.note_scraped("steam:620");
    ctx.set_database(false, true);
    db.note_scraped("steam:620");
    assert_eq!(db.queued(), Vec::<String>::new());
    ctx.set_database(true, true);
    db.lookup(&game(json!({}))).await;
    db.note_scraped("steam:620");
    assert_eq!(db.queued(), Vec::<String>::new());
    ctx.finish().await;
}

#[tokio::test]
async fn marks_what_the_relay_found_present_or_refused_and_sends_in_batches() {
    let ctx = Ctx::new();
    for i in 1..=GAME_DB_MAX_ROWS_PER_REQUEST + 2 {
        ctx.set_game(game(
            json!({ "id": format!("steam:{i}"), "externalId": i.to_string() }),
        ));
    }
    ctx.set_handler(contribute_answer(
        |keys| {
            json!({
                "ok": true,
                "added": keys.iter().skip(2).collect::<Vec<_>>(),
                "present": keys.iter().take(1).collect::<Vec<_>>(),
                "refused": [{ "key": keys.get(1), "error": "no" }]
            })
        },
        200,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    for id in ctx.game_ids() {
        db.note_scraped(&id);
    }
    db.flush().await;
    let sizes: Vec<usize> = ctx.posts().iter().map(|p| row_keys(p).len()).collect();
    assert_eq!(sizes, vec![GAME_DB_MAX_ROWS_PER_REQUEST, 2]);
    assert_eq!(db.sent_result("steam-1"), Some(SentResult::Present));
    assert_eq!(db.sent_result("steam-2"), Some(SentResult::Refused));
    assert_eq!(db.sent_result("steam-3"), Some(SentResult::Added));
    assert_eq!(db.queued(), Vec::<String>::new());
    ctx.finish().await;
}

#[tokio::test]
async fn keeps_the_games_the_relay_left_for_later_and_sends_them_again() {
    let ctx = Ctx::new();
    for i in 1..=3 {
        ctx.set_game(game(
            json!({ "id": format!("steam:{i}"), "externalId": i.to_string() }),
        ));
    }
    ctx.set_handler(contribute_answer(
        |keys| {
            json!({
                "ok": true,
                "added": keys.iter().take(1).collect::<Vec<_>>(),
                "present": [],
                "refused": [],
                "later": keys.iter().skip(1).collect::<Vec<_>>()
            })
        },
        200,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    for id in ctx.game_ids() {
        db.note_scraped(&id);
    }
    db.flush().await;
    assert_eq!(db.sent_result("steam-1"), Some(SentResult::Added));
    assert_eq!(db.queued(), strings(&["steam-2", "steam-3"]));
    ctx.set_handler(contribute_answer(
        |keys| json!({ "ok": true, "added": keys, "later": [] }),
        200,
    ));
    db.flush().await;
    let posts = ctx.posts();
    assert_eq!(row_keys(&posts[1]), strings(&["steam-2", "steam-3"]));
    assert_eq!(db.queued(), Vec::<String>::new());
    assert_eq!(db.sent_result("steam-3"), Some(SentResult::Added));
    ctx.finish().await;
}

#[tokio::test]
async fn waits_for_the_relay_retry_after_on_429_and_keeps_the_games() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_handler(contribute_answer(
        |_keys| json!({ "ok": false, "error": "slow down" }),
        429,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    db.note_scraped("steam:620");
    db.flush().await;
    assert_eq!(db.queued(), strings(&["steam-620"]));
    assert_eq!(ctx.posts().len(), 1);
    db.flush().await;
    assert_eq!(ctx.posts().len(), 1);
    ctx.advance(FLUSH_RETRY_MS + 60_000);
    ctx.set_handler(contribute_answer(
        |keys| json!({ "ok": true, "added": keys }),
        200,
    ));
    db.flush().await;
    assert_eq!(ctx.posts().len(), 2);
    assert_eq!(db.queued(), Vec::<String>::new());
    ctx.finish().await;
}

#[tokio::test]
async fn drops_a_batch_the_relay_refuses_as_a_whole_400_and_retries_other_errors_later() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_handler(contribute_answer(
        |_keys| json!({ "ok": false, "error": "bad" }),
        503,
    ));
    let db = ctx.create();
    db.load().await.expect("loaded");
    db.note_scraped("steam:620");
    db.flush().await;
    assert_eq!(db.queued(), strings(&["steam-620"]));
    ctx.advance(FLUSH_RETRY_MS + 1);
    ctx.set_handler(contribute_answer(
        |_keys| json!({ "ok": false, "error": "bad" }),
        400,
    ));
    db.flush().await;
    assert_eq!(db.queued(), Vec::<String>::new());
    assert_eq!(db.sent_result("steam-620"), Some(SentResult::Refused));
    ctx.finish().await;
}

#[tokio::test]
async fn waits_without_a_relay_and_skips_games_gone_or_found_in_the_database_meanwhile() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_game(game(json!({ "id": "steam:400", "externalId": "400" })));
    ctx.set_relay("");
    let db = ctx.create();
    db.load().await.expect("loaded");
    db.note_scraped("steam:620");
    db.note_scraped("steam:400");
    db.flush().await;
    assert_eq!(ctx.posts().len(), 0);
    assert_eq!(db.queued(), strings(&["steam-620", "steam-400"]));
    ctx.games.lock().shift_remove("steam:400");
    ctx.set_relay(&format!("{RELAY}/"));
    ctx.set_handler(contribute_answer(
        |keys| json!({ "ok": true, "added": keys }),
        200,
    ));
    db.flush().await;
    let post = ctx.posts().into_iter().next().expect("a POST");
    assert_eq!(post.url, format!("{RELAY}/contribute"));
    assert_eq!(row_keys(&post), strings(&["steam-620"]));
    ctx.finish().await;
}

#[tokio::test]
async fn keeps_the_queue_and_the_sent_keys_across_a_restart() {
    let ctx = Ctx::new();
    ctx.set_game(game(json!({})));
    ctx.set_relay("");
    let first = ctx.create();
    first.load().await.expect("loaded");
    first.note_scraped("steam:620");
    first.dispose().await;
    let second = ctx.create();
    second.load().await.expect("loaded");
    assert_eq!(second.queued(), strings(&["steam-620"]));
    ctx.finish().await;
}
