// Port of src/main/achievements/store-scan.test.ts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp_play::RECOMP_ACHIEVEMENTS_SOURCE;
use playout_shared::store_achievements::STORE_ACHIEVEMENTS_NONE;
use playout_shared::types::{
    AchievementsInfo, AchievementsProvider, Game, GameMetadata, GameMetadataAchievements,
    OwnedGame, ScannedGame, SourceId, StoreSourceId,
};
use serde_json::{json, Value};

use super::scan_scheduler::SCAN_PARK_AFTER;
use super::store_scan::{
    create_store_scan, StoreAchievementsProvider, StoreRead, StoreReadPriority, StoreScan,
    StoreScanCounts, StoreScanCountsExtra, StoreScanDeps,
};
use crate::events::EventBus;
use crate::logger::Logger;
use crate::scrapers::http::{HttpError, HttpErrorInfo};
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;

const SOURCE: &str = "test-achievements";

#[derive(Debug)]
struct RefusedError;

impl std::fmt::Display for RefusedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("refused")
    }
}

impl std::error::Error for RefusedError {}

/// `new HttpError(message, { status, url: 'https://store' })`.
fn http_error(message: &str, status: u16) -> anyhow::Error {
    anyhow::Error::new(HttpError::new(
        message,
        HttpErrorInfo {
            status: status.into(),
            url: "https://store".into(),
            ..Default::default()
        },
    ))
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn until(predicate: impl Fn() -> bool) {
    let start = Instant::now();
    while !predicate() {
        assert!(start.elapsed() <= Duration::from_millis(3000), "timed out");
        sleep(5).await;
    }
}

fn list(unlocked: i64, total: i64) -> StoreRead {
    StoreRead::List {
        info: AchievementsInfo {
            provider: Some(AchievementsProvider::Gog),
            total,
            unlocked,
            list: Vec::new(),
            ..Default::default()
        },
    }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn gog_game(id: &str) -> ScannedGame {
    serde_json::from_value(json!({
        "source": "gog",
        "externalId": id,
        "platformId": "gog",
        "title": format!("Game {id}"),
        "launch": { "kind": "uri", "uri": format!("goggalaxy://openGameView/{id}") },
        "tracking": { "mode": "none" },
        "extra": { "gogProductId": id }
    }))
    .expect("a scanned game")
}

/// `library.applyMetadata(id, { metadata: { achievements, sources } }, { overwrite: true, quiet: true })`.
fn set_achievements(
    library: &LibraryService,
    id: &str,
    counts: StoreScanCounts,
    sources: Option<IndexMap<String, String>>,
) {
    library
        .apply_metadata(
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    achievements: Some(GameMetadataAchievements {
                        unlocked: counts.unlocked,
                        total: counts.total,
                        updated_at: now_iso(),
                    }),
                    sources,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                quiet: Some(true),
                ..Default::default()
            },
        )
        .expect("the counts written");
}

type ReadFn = Arc<
    dyn Fn(&Game, &str, StoreReadPriority) -> BoxFuture<'static, anyhow::Result<StoreRead>>
        + Send
        + Sync,
>;

/// A read that answers at once.
fn reader(answer: impl Fn(&Game) -> anyhow::Result<StoreRead> + Send + Sync + 'static) -> ReadFn {
    Arc::new(move |game, _key, _priority| {
        let read = answer(game);
        async move { read }.boxed()
    })
}

/// The provider under test; `calls` is what `vi.fn` kept of every read (the game's id and the priority).
struct TestProvider {
    read: ReadFn,
    calls: Mutex<Vec<(String, StoreReadPriority)>>,
}

impl TestProvider {
    fn call_count(&self) -> usize {
        self.calls.lock().len()
    }

    fn calls_for(&self, game_id: &str) -> usize {
        self.calls
            .lock()
            .iter()
            .filter(|(id, _)| id == game_id)
            .count()
    }
}

#[async_trait]
impl StoreAchievementsProvider for TestProvider {
    fn id(&self) -> &str {
        "test"
    }

    fn source(&self) -> &str {
        SOURCE
    }

    fn key_of(&self, game: &Game) -> Option<String> {
        (game.source.as_str() == "gog").then(|| game.external_id.clone())
    }

    async fn read(
        &self,
        game: &Game,
        key: &str,
        priority: StoreReadPriority,
    ) -> anyhow::Result<StoreRead> {
        self.calls.lock().push((game.id.clone(), priority));
        let read = (self.read)(game, key, priority);
        read.await
    }

    fn is_auth_error(&self, err: &anyhow::Error) -> bool {
        err.downcast_ref::<RefusedError>().is_some()
    }
}

/// beforeEach / afterEach.
struct Fixture {
    dir: tempfile::TempDir,
    library: Arc<LibraryService>,
    #[allow(dead_code)]
    announced: Arc<Mutex<Vec<Vec<String>>>>,
    running: Arc<AtomicBool>,
    /// How long the disk takes to save the record.
    save_ms: Arc<AtomicU64>,
    scan: Mutex<Option<StoreScan>>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("playout-store-scan-")
            .tempdir()
            .expect("a temp dir");
        let lib_store = Arc::new(LibraryStore::new(dir.path().join("library.json")));
        let sessions = Arc::new(SessionsStore::new(dir.path().join("sessions.json")));
        lib_store.load().await.expect("library");
        sessions.load().await.expect("sessions");
        let events = Arc::new(EventBus::with_broadcast(|_, _| {}));
        Fixture {
            dir,
            library: Arc::new(LibraryService::new(lib_store, sessions, events)),
            announced: Arc::new(Mutex::new(Vec::new())),
            running: Arc::new(AtomicBool::new(false)),
            save_ms: Arc::new(AtomicU64::new(0)),
            scan: Mutex::new(None),
        }
    }

    /// `library.mergeScan('gog', ids.map(gogGame)).newGameIds`.
    fn add_games(&self, ids: &[&str]) -> Vec<String> {
        let games: Vec<ScannedGame> = ids.iter().map(|id| gog_game(id)).collect();
        self.library
            .merge_scan(SourceId::Gog, games, None)
            .new_game_ids
    }

    fn create_scan(&self, read: ReadFn, backoff_ms: i64) -> (StoreScan, Arc<TestProvider>) {
        let provider = Arc::new(TestProvider {
            read,
            calls: Mutex::new(Vec::new()),
        });
        let library = self.library.clone();
        let announced = self.announced.clone();
        let running = self.running.clone();
        let save_ms = self.save_ms.clone();
        let scan = create_store_scan(
            provider.clone(),
            StoreScanDeps {
                library: self.library.clone(),
                log: Logger::silent(),
                cache_dir: self.dir.path().to_path_buf(),
                write: Arc::new(move |file, value: Value| {
                    let save_ms = save_ms.load(Ordering::SeqCst);
                    async move {
                        if save_ms > 0 {
                            sleep(save_ms).await;
                        }
                        tokio::fs::write(&file, serde_json::to_string(&value)?).await?;
                        Ok(())
                    }
                    .boxed()
                }),
                write_counts: Arc::new(
                    move |game_id: &str, counts: StoreScanCounts, extra: StoreScanCountsExtra| {
                        set_achievements(&library, game_id, counts, extra.sources);
                        true
                    },
                ),
                announce: Arc::new(move |ids: Vec<String>| {
                    if !ids.is_empty() {
                        announced.lock().push(ids);
                    }
                }),
                game_running: Arc::new(move || running.load(Ordering::SeqCst)),
                start_delay_ms: 0,
                kick_delay_ms: 5,
                gap_ms: 0,
                backoff_ms,
            },
        );
        *self.scan.lock() = Some(scan.clone());
        (scan, provider)
    }

    fn counts(&self, id: &str) -> Option<StoreScanCounts> {
        let achievements = self.library.get_game(id)?.metadata.achievements?;
        Some(StoreScanCounts {
            unlocked: achievements.unlocked,
            total: achievements.total,
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(scan) = self.scan.lock().take() {
            scan.dispose();
        }
    }
}

fn counts(unlocked: i64, total: i64) -> Option<StoreScanCounts> {
    Some(StoreScanCounts { unlocked, total })
}

// --- the store achievements scan ---

#[tokio::test]
async fn goes_on_past_one_game_whose_read_the_store_refused_and_asks_that_game_again_later() {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1", "2"]);
    let (a, b) = (&ids[0], &ids[1]);
    let refuse = Arc::new(AtomicBool::new(true));
    let read = {
        let refuse = refuse.clone();
        reader(move |game| {
            if game.external_id == "1" && refuse.load(Ordering::SeqCst) {
                return Err(RefusedError.into());
            }
            Ok(list(2, 5))
        })
    };
    let (s, _provider) = fx.create_scan(read, 10);
    s.sync().await;
    assert_eq!(fx.counts(b), counts(2, 5));
    assert_eq!(fx.counts(a), None);
    refuse.store(false, Ordering::SeqCst);
    until(|| fx.counts(a).is_some_and(|c| c.unlocked == 2)).await;
}

#[tokio::test]
async fn stops_when_the_account_is_refused_for_two_different_games_in_a_row_and_goes_on_after_a_sign_in(
) {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1", "2", "3"]);
    let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
    let refuse = Arc::new(AtomicBool::new(true));
    let read = {
        let refuse = refuse.clone();
        reader(move |_game| {
            if refuse.load(Ordering::SeqCst) {
                return Err(RefusedError.into());
            }
            Ok(list(1, 4))
        })
    };
    let (s, provider) = fx.create_scan(read, 60_000);
    s.sync().await;
    assert_eq!(provider.call_count(), 2);
    // Waiting for a sign-in: a library change asks nothing.
    s.kick();
    sleep(40).await;
    assert_eq!(provider.call_count(), 2);
    refuse.store(false, Ordering::SeqCst);
    s.sync().await;
    // The game refused second and the one never asked are read now; the first waits out its pause.
    assert_eq!(fx.counts(b), counts(1, 4));
    assert_eq!(fx.counts(c), counts(1, 4));
    assert_eq!(fx.counts(a), None);
}

#[tokio::test]
async fn parks_a_game_whose_read_keeps_failing_without_holding_the_others_up() {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1", "2"]);
    let (a, b) = (&ids[0], &ids[1]);
    let read = reader(|game| {
        if game.external_id == "1" {
            return Err(http_error("HTTP 500", 500));
        }
        Ok(list(3, 3))
    });
    let (s, provider) = fx.create_scan(read, 1);
    s.sync().await;
    assert_eq!(fx.counts(b), counts(3, 3));
    let calls = || provider.calls_for(a);
    until(|| calls() == SCAN_PARK_AFTER as usize).await;
    sleep(60).await;
    assert_eq!(calls(), SCAN_PARK_AFTER as usize);
    let record: Value = serde_json::from_str(
        &tokio::fs::read_to_string(fx.dir.path().join("test-scans.json"))
            .await
            .expect("the scan record"),
    )
    .expect("json");
    assert!(record[a.as_str()]["parkedAt"].is_number());
}

#[tokio::test]
async fn pauses_every_game_on_a_rate_limit() {
    let fx = Fixture::new().await;
    fx.add_games(&["1", "2"]);
    let read = reader(|_game| Err(http_error("HTTP 429", 429)));
    let (s, provider) = fx.create_scan(read, 60_000);
    s.sync().await;
    // The first game's 429 stops the pass: the second is not asked during the pause.
    assert_eq!(provider.call_count(), 1);
    s.kick();
    sleep(40).await;
    assert_eq!(provider.call_count(), 1);
}

// Not in the TypeScript tests: there the pause ran while the record was being saved.
#[tokio::test]
async fn the_pause_after_a_failure_starts_once_the_record_is_saved() {
    let fx = Fixture::new().await;
    fx.add_games(&["1", "2"]);
    fx.save_ms.store(200, Ordering::SeqCst);
    let read = reader(|_game| Err(http_error("HTTP 429", 429)));
    let (s, provider) = fx.create_scan(read, 50);
    s.sync().await;
    // The save took longer than the pause: no second pass started on the end of the first.
    assert_eq!(provider.call_count(), 1);
    // The scan still goes on by itself.
    until(|| provider.call_count() == 2).await;
}

#[tokio::test]
async fn writes_nothing_for_a_read_that_was_under_way_when_the_account_signed_out() {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1"]);
    let a = &ids[0];
    let (answer, answered) = tokio::sync::oneshot::channel::<StoreRead>();
    let answered = Arc::new(Mutex::new(Some(answered)));
    let read: ReadFn = Arc::new(move |_game, _key, _priority| {
        let answered = answered.lock().take();
        async move {
            match answered {
                Some(answered) => Ok(answered.await?),
                None => Err(anyhow::anyhow!("read twice")),
            }
        }
        .boxed()
    });
    let (s, provider) = fx.create_scan(read, 10);
    let pass = s.sync();
    until(|| provider.call_count() == 1).await;
    s.signed_out();
    answer.send(list(5, 5)).expect("the read still waits");
    pass.await;
    assert_eq!(fx.counts(a), None);
}

#[tokio::test]
async fn keeps_a_recompilations_counts_when_the_store_says_the_game_has_none() {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1"]);
    let a = &ids[0];
    let mut sources = IndexMap::new();
    sources.insert(
        RECOMP_ACHIEVEMENTS_SOURCE.to_string(),
        "github:someone/recomp".to_string(),
    );
    set_achievements(
        &fx.library,
        a,
        StoreScanCounts {
            unlocked: 1,
            total: 2,
        },
        Some(sources),
    );
    let (s, _provider) = fx.create_scan(reader(|_game| Ok(StoreRead::None)), 10);
    s.sync().await;
    let game = fx.library.get_game(a).expect("the game");
    assert_eq!(
        game.metadata
            .sources
            .as_ref()
            .and_then(|sources| sources.get(SOURCE))
            .map(String::as_str),
        Some(STORE_ACHIEVEMENTS_NONE)
    );
    assert_eq!(fx.counts(a), counts(1, 2));
}

#[tokio::test]
async fn reads_the_installed_games_first_and_a_page_open_ahead_of_the_scan() {
    let fx = Fixture::new().await;
    let owned: Vec<OwnedGame> =
        serde_json::from_value(json!([{ "externalId": "9", "title": "Owned Only" }]))
            .expect("an owned game");
    fx.library.merge_owned(StoreSourceId::Gog, &owned, None);
    let installed = fx.add_games(&["1"]).remove(0);
    let (s, provider) = fx.create_scan(reader(|_game| Ok(list(0, 1))), 10);
    s.sync().await;
    assert_eq!(
        provider.calls.lock().first().cloned(),
        Some((installed.clone(), StoreReadPriority::Scan))
    );
    let game = fx.library.get_game(&installed).expect("the installed game");
    s.load(&game).await.expect("the page's read");
    assert_eq!(
        provider.calls.lock().last().cloned(),
        Some((installed.clone(), StoreReadPriority::Page))
    );
}

#[tokio::test]
async fn reads_nothing_while_a_game_runs() {
    let fx = Fixture::new().await;
    fx.add_games(&["1"]);
    fx.running.store(true, Ordering::SeqCst);
    let (s, provider) = fx.create_scan(reader(|_game| Ok(list(1, 1))), 10);
    s.sync().await;
    assert_eq!(provider.call_count(), 0);
}

// Not in the TS tests: its `if (!key)` also leaves out a game whose store id is an empty text.
#[tokio::test]
async fn reads_nothing_of_a_game_without_a_store_id() {
    let fx = Fixture::new().await;
    let ids = fx.add_games(&["1"]);
    let (s, provider) = fx.create_scan(reader(|_game| Ok(list(1, 1))), 10);
    let mut game = fx.library.get_game(&ids[0]).expect("the game");
    game.external_id = String::new();
    assert!(s.handles(&game));
    assert_eq!(s.load(&game).await.expect("an answer"), None);
    assert_eq!(provider.call_count(), 0);
}
