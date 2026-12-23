// Port of src/main/achievements/achievements-service.test.ts.
//
// Each `describe` is a module here. The TS tests ran on real timers over a real LibraryService in a temp folder; so do
// these (the service compares ISO dates of the wall clock, which a paused tokio clock would not move).

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{SecondsFormat, TimeZone, Utc};
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::ra_consoles::RA_NONE;
use playout_shared::recomp_play::RECOMP_ACHIEVEMENTS_SOURCE;
use playout_shared::steam_achievements::{
    known_without_steam_achievements, STEAM_ACHIEVEMENTS_NONE, STEAM_ACHIEVEMENTS_SOURCE,
};
use playout_shared::store_achievements::{
    known_without_store_achievements, EPIC_ACHIEVEMENTS_SOURCE, GOG_ACHIEVEMENTS_SOURCE,
};
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoPoints, AchievementsProvider, Game, OwnedGame, PlayOutEvent,
    PlayOutEventName, RetroAchievementsStatus, RetroAchievementsStatusState, ScannedGame, Settings,
    SourceId, StoreSourceId,
};
use serde_json::{json, Value};

use super::achievements_service::*;
use super::retroachievements::{
    RaAuthError, RaCredentials, RaGame, RaProfile, RaProgress, RaRecentGame,
};
use super::steam::{
    SteamAuthError, SteamCredential, SteamKeyCredential, SteamProgress, SteamTokenCredential,
    KEY_PROGRESS_BATCH,
};
use super::store_scan::{StoreRead, StoreReadPriority};
use crate::events::EventBus;
use crate::logger::create_logger;
use crate::recomp::achievements::RecompAchievementsReader;
use crate::scrapers::http::{set_fetch_for_tests, FetchRequest, HttpError, HttpErrorInfo};
use crate::services::library_service::{
    ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService, SyncedSession,
};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;
use crate::store::settings_store::SettingsStore;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

const STEAM_ID: &str = "7656119";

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

/// `Date.now()`.
fn date_now() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .expect("a valid time")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `new Date().toISOString()`.
fn iso_now() -> String {
    iso(date_now())
}

/// `[...list].sort()`.
fn sorted<T: Ord>(mut list: Vec<T>) -> Vec<T> {
    list.sort();
    list
}

type Answer<A, R> = Arc<dyn Fn(A) -> BoxFuture<'static, R> + Send + Sync>;

/// `vi.fn(...)`: what it was called with, and its answers (those set for one call first).
struct Mock<A, R> {
    calls: Mutex<Vec<A>>,
    once: Mutex<VecDeque<Answer<A, R>>>,
    answer: Mutex<Answer<A, R>>,
}

fn at_once<A: 'static, R: Send + 'static>(
    answer: impl Fn(A) -> R + Send + Sync + 'static,
) -> Answer<A, R> {
    Arc::new(move |args| {
        let result = answer(args);
        async move { result }.boxed()
    })
}

fn later<A: 'static, R: 'static, F>(answer: impl Fn(A) -> F + Send + Sync + 'static) -> Answer<A, R>
where
    F: Future<Output = R> + Send + 'static,
{
    Arc::new(move |args| answer(args).boxed())
}

impl<A: Clone + Send + 'static, R: Send + 'static> Mock<A, R> {
    fn with(answer: Answer<A, R>) -> Arc<Self> {
        Arc::new(Mock {
            calls: Mutex::new(Vec::new()),
            once: Mutex::new(VecDeque::new()),
            answer: Mutex::new(answer),
        })
    }

    /// `vi.fn(async (args) => answer)`.
    fn new(answer: impl Fn(A) -> R + Send + Sync + 'static) -> Arc<Self> {
        Self::with(at_once(answer))
    }

    /// `mockImplementation` / `mockResolvedValue` / `mockRejectedValue`.
    fn set(&self, answer: impl Fn(A) -> R + Send + Sync + 'static) {
        *self.answer.lock() = at_once(answer);
    }

    /// `mockImplementationOnce` and its like.
    fn push_once(&self, answer: Answer<A, R>) {
        self.once.lock().push_back(answer);
    }

    fn call(&self, args: A) -> BoxFuture<'static, R> {
        self.calls.lock().push(args.clone());
        let once = self.once.lock().pop_front();
        let answer = once.unwrap_or_else(|| self.answer.lock().clone());
        answer(args)
    }

    /// `mock.calls`.
    fn calls(&self) -> Vec<A> {
        self.calls.lock().clone()
    }

    fn count(&self) -> usize {
        self.calls.lock().len()
    }

    /// `mockClear()`.
    fn clear(&self) {
        self.calls.lock().clear();
    }
}

type SteamProgressMock =
    Mock<(Vec<i64>, SteamCredential), anyhow::Result<IndexMap<i64, SteamProgress>>>;
type SteamGameMock = Mock<(i64, SteamCredential), anyhow::Result<Option<AchievementsInfo>>>;
type SteamCountMock = Mock<i64, anyhow::Result<Option<i64>>>;
type AccountMock = Mock<bool, anyhow::Result<Option<SteamCredential>>>;
type RaProfileMock = Mock<RaCredentials, anyhow::Result<Option<RaProfile>>>;
type RaGameListMock = Mock<(u32, RaCredentials), anyhow::Result<Vec<RaGame>>>;
type RaCompletionMock = Mock<RaCredentials, anyhow::Result<Vec<RaProgress>>>;
type RaGameMock = Mock<(i64, RaCredentials), anyhow::Result<Option<AchievementsInfo>>>;
type RaRecentMock = Mock<RaCredentials, anyhow::Result<Vec<RaRecentGame>>>;
type HashRomMock = Mock<(PathBuf, u32), anyhow::Result<Option<String>>>;
type StoreReadMock = Mock<(String, StoreReadPriority), anyhow::Result<StoreRead>>;
type RecompReadMock = Mock<(String, String), anyhow::Result<Option<AchievementsInfo>>>;

/// The mock as the service takes it: a function of one argument, or of two.
macro_rules! as_fn {
    ($mock:expr, 1) => {{
        let mock = $mock.clone();
        Some(Arc::new(move |a| mock.call(a)) as _)
    }};
    ($mock:expr, 2) => {{
        let mock = $mock.clone();
        Some(Arc::new(move |a, b| mock.call((a, b))) as _)
    }};
}

fn http_error_after(
    message: &str,
    status: u16,
    url: &str,
    retry_after_ms: Option<i64>,
) -> anyhow::Error {
    HttpError::new(
        message,
        HttpErrorInfo {
            status,
            url: url.to_string(),
            retry_after_ms,
            ..Default::default()
        },
    )
    .into()
}

/// `new HttpError(message, { status, url })`.
fn http_error(message: &str, status: u16, url: &str) -> anyhow::Error {
    http_error_after(message, status, url, None)
}

fn steam_auth_error() -> anyhow::Error {
    SteamAuthError::new().into()
}

/// A Steam scan entry; `overrides` replaces whole fields (null: the field is left out).
fn scanned(overrides: Value) -> ScannedGame {
    let mut game = json!({
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Steam\\steamapps\\common\\Portal 2" },
        "extra": { "steamAppId": 620 }
    });
    let fields = game.as_object_mut().expect("an object");
    for (key, value) in overrides.as_object().expect("an object") {
        if value.is_null() {
            fields.shift_remove(key);
        } else {
            fields.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(game).expect("a valid scan entry")
}

fn portal() -> ScannedGame {
    scanned(json!({}))
}

/// `scanned({ externalId: String(appId), title, extra: { steamAppId: appId } })`.
fn steam_app(app_id: i64, title: &str) -> ScannedGame {
    scanned(json!({
        "externalId": app_id.to_string(),
        "title": title,
        "extra": { "steamAppId": app_id }
    }))
}

fn tf2() -> ScannedGame {
    steam_app(440, "Team Fortress 2")
}

fn cod() -> ScannedGame {
    steam_app(2640, "CoD UO")
}

fn epic_with_appid() -> ScannedGame {
    scanned(json!({
        "source": "epic",
        "externalId": "hades",
        "platformId": "epic",
        "title": "Hades",
        "extra": { "steamAppId": 1145360 },
        "launch": { "kind": "uri", "uri": "com.epicgames.launcher://apps/hades" }
    }))
}

fn epic_no_appid() -> ScannedGame {
    scanned(json!({
        "source": "epic",
        "externalId": "fortnite",
        "platformId": "epic",
        "title": "Fortnite",
        "extra": null,
        "launch": { "kind": "uri", "uri": "com.epicgames.launcher://apps/fortnite" }
    }))
}

fn ra_game(id: i64, title: &str, achievements: i64, hashes: &[&str]) -> RaGame {
    RaGame {
        id,
        title: title.to_string(),
        console_id: 3,
        achievements,
        points: achievements * 5,
        icon: None,
        hashes: hashes.iter().map(|hash| hash.to_string()).collect(),
    }
}

fn snes_games() -> Vec<RaGame> {
    vec![
        ra_game(228, "Super Mario World", 96, &["aaa111"]),
        ra_game(319, "Chrono Trigger", 77, &[]),
        ra_game(400, "Mega Man X", 40, &[]),
        ra_game(401, "Mega Man X", 12, &[]),
        ra_game(500, "~Hack~ Super Metroid", 30, &[]),
        ra_game(600, "Donkey Kong Country", 0, &[]),
    ]
}

fn list_info(unlocked: i64, total: i64) -> AchievementsInfo {
    AchievementsInfo {
        total,
        unlocked,
        ..Default::default()
    }
}

fn provided(provider: AchievementsProvider, unlocked: i64, total: i64) -> AchievementsInfo {
    AchievementsInfo {
        provider: Some(provider),
        ..list_info(unlocked, total)
    }
}

fn ra_info(unlocked: i64, total: i64) -> AchievementsInfo {
    provided(AchievementsProvider::Retroachievements, unlocked, total)
}

/// `new Map([[appId, { unlocked, total }], ...])`, from `(app id, unlocked, total)`.
fn progress(counts: &[(i64, i64, i64)]) -> IndexMap<i64, SteamProgress> {
    counts
        .iter()
        .map(|&(id, unlocked, total)| (id, SteamProgress { unlocked, total }))
        .collect()
}

/// `vi.fn(async () => new Map(counts))`.
fn progress_mock(counts: &[(i64, i64, i64)]) -> Arc<SteamProgressMock> {
    let counts = progress(counts);
    Mock::new(move |_| Ok(counts.clone()))
}

/// The same counts for every app asked about.
fn progress_of_all(ids: &[i64], unlocked: i64, total: i64) -> IndexMap<i64, SteamProgress> {
    ids.iter()
        .map(|id| (*id, SteamProgress { unlocked, total }))
        .collect()
}

/// `vi.fn(async () => count)`.
fn count_mock(count: Option<i64>) -> Arc<SteamCountMock> {
    Mock::new(move |_| Ok(count))
}

/// `vi.fn(async () => info)`.
fn game_mock(info: Option<AchievementsInfo>) -> Arc<SteamGameMock> {
    Mock::new(move |_| Ok(info.clone()))
}

fn token_credential(steam_id64: &str, access_token: &str) -> SteamCredential {
    SteamCredential::Token(SteamTokenCredential {
        steam_id64: steam_id64.to_string(),
        access_token: access_token.to_string(),
    })
}

fn key_credential() -> SteamCredential {
    SteamCredential::Key(SteamKeyCredential {
        steam_id64: STEAM_ID.to_string(),
        key: "KEY".to_string(),
    })
}

fn is_key(credential: &SteamCredential) -> bool {
    matches!(credential, SteamCredential::Key(_))
}

/// A signed-in Steam account that always has a stored token.
fn token_for(steam_id64: &str) -> SteamAccountCredential {
    let credential = token_credential(steam_id64, "stored");
    Arc::new(move |_refresh| {
        let credential = credential.clone();
        async move { Ok(Some(credential)) }.boxed()
    })
}

fn token() -> SteamAccountCredential {
    token_for(STEAM_ID)
}

/// A Steam account with no token stored.
fn no_token() -> SteamAccountCredential {
    Arc::new(|_refresh| async { Ok(None) }.boxed())
}

/// The account as the service takes it.
fn account_fn(mock: &Arc<AccountMock>) -> SteamAccountCredential {
    let mock = mock.clone();
    Arc::new(move |refresh| mock.call(refresh))
}

/// An account whose stored token is replaced by a fresh one on a refresh.
fn refreshing_account() -> Arc<AccountMock> {
    Mock::new(|refresh| {
        Ok(Some(token_credential(
            STEAM_ID,
            if refresh { "fresh" } else { "stored" },
        )))
    })
}

fn ra_creds() -> RaCredentials {
    RaCredentials {
        username: "Jeremy".to_string(),
        api_key: "ra-key".to_string(),
    }
}

fn flag(value: bool) -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(value))
}

fn is_set(flag: &AtomicBool) -> bool {
    flag.load(Ordering::SeqCst)
}

fn set_flag(flag: &AtomicBool, value: bool) {
    flag.store(value, Ordering::SeqCst);
}

fn text(value: &str) -> Option<String> {
    Some(value.to_string())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// Collects the warnings logged on this thread (the TS tests looked at `log.warn`).
struct WarnCapture {
    lines: Arc<Mutex<Vec<String>>>,
}

struct TextVisitor(String);

impl tracing::field::Visit for TextVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let _ = write!(self.0, "{}={value:?} ", field.name());
    }
}

impl tracing::Subscriber for WarnCapture {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            let mut visitor = TextVisitor(String::new());
            event.record(&mut visitor);
            self.lines.lock().push(visitor.0);
        }
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// `createService`'s second argument.
#[derive(Default)]
struct ExtraDeps {
    game_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    hash_for_clients: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// `{ gameRunning: () => running }`.
fn game_running(running: &Arc<AtomicBool>) -> ExtraDeps {
    let running = running.clone();
    ExtraDeps {
        game_running: Some(Arc::new(move || is_set(&running))),
        hash_for_clients: None,
    }
}

/// The ROMs of the signed-in sync, by role.
struct Roms {
    smw: String,
    chrono: String,
    megaman: String,
    metroid: String,
    dkc: String,
}

impl Roms {
    fn all(&self) -> Vec<String> {
        vec![
            self.smw.clone(),
            self.chrono.clone(),
            self.megaman.clone(),
            self.metroid.clone(),
            self.dkc.clone(),
        ]
    }
}

/// beforeEach / afterEach, and what the TS tests did through the module's variables.
struct Fixture {
    dir: tempfile::TempDir,
    library: Arc<LibraryService>,
    settings: Arc<SettingsStore>,
    events: Arc<EventBus>,
    changed: Arc<Mutex<Vec<Vec<String>>>>,
    statuses: Arc<Mutex<Vec<RetroAchievementsStatus>>>,
    services: Mutex<Vec<AchievementsService>>,
    fetches: Arc<AtomicUsize>,
    warnings: Arc<Mutex<Vec<String>>>,
    _capture: tracing::subscriber::DefaultGuard,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("playout-ach-")
            .tempdir()
            .expect("a temp dir");
        let warnings: Arc<Mutex<Vec<String>>> = Arc::default();
        let events = Arc::new(EventBus::new(None));
        let changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
        let statuses: Arc<Mutex<Vec<RetroAchievementsStatus>>> = Arc::default();
        // The listeners stay as long as the bus (dropping what `on` returns removes nothing).
        drop(events.on(PlayOutEventName::LibraryChanged, {
            let changed = changed.clone();
            move |event| {
                if let PlayOutEvent::LibraryChanged(p) = event {
                    if p.reason.as_str() == "metadata" {
                        changed.lock().push(p.game_ids.clone().unwrap_or_default());
                    }
                }
            }
        }));
        drop(events.on(PlayOutEventName::RetroachievementsStatus, {
            let statuses = statuses.clone();
            move |event| {
                if let PlayOutEvent::RetroachievementsStatus(status) = event {
                    statuses.lock().push(status.clone());
                }
            }
        }));
        let lib_store = Arc::new(LibraryStore::new(dir.path().join("library.json")));
        let sessions = Arc::new(SessionsStore::new(dir.path().join("sessions.json")));
        let settings = Arc::new(SettingsStore::new(dir.path().join("settings.json")));
        lib_store.load().await.expect("library");
        sessions.load().await.expect("sessions");
        settings.load().await.expect("settings");
        // Nothing in here may reach the network: every call goes through the injected fakes.
        let fetches = Arc::new(AtomicUsize::new(0));
        set_fetch_for_tests(Some({
            let fetches = fetches.clone();
            Arc::new(move |_request: FetchRequest| {
                fetches.fetch_add(1, Ordering::SeqCst);
                async { Err(anyhow::anyhow!("unexpected network call")) }.boxed()
            })
        }));
        // Before the capture: the first logger of the process puts the app's own sink in place.
        drop(create_logger("achievements"));
        let capture = tracing::subscriber::set_default(WarnCapture {
            lines: warnings.clone(),
        });
        Fixture {
            library: Arc::new(LibraryService::new(lib_store, sessions, events.clone())),
            settings,
            events,
            changed,
            statuses,
            services: Mutex::new(Vec::new()),
            fetches,
            warnings,
            _capture: capture,
            dir,
        }
    }

    /// `createService(options, extraDeps)`.
    fn create_with(&self, options: AchievementsOptions, extra: ExtraDeps) -> AchievementsService {
        let service = create_achievements_service(
            AchievementsDeps {
                settings: self.settings.clone(),
                library: self.library.clone(),
                events: self.events.clone(),
                log: create_logger("achievements"),
                cache_dir: self.cache_dir(),
                game_running: extra.game_running,
                hash_for_clients: extra.hash_for_clients,
            },
            Some(AchievementsOptions {
                settings_delay_ms: options.settings_delay_ms.or(Some(5)),
                // The Steam scan runs when a test asks (sync_steam), without its start-up wait or request gaps.
                // Steam's own list says every game has achievements unless a test says otherwise.
                steam_start_delay_ms: options.steam_start_delay_ms.or(Some(0)),
                steam_kick_delay_ms: options.steam_kick_delay_ms.or(Some(5)),
                steam_scan_gap_ms: options.steam_scan_gap_ms.or(Some(0)),
                steam_count: options
                    .steam_count
                    .clone()
                    .or_else(|| as_fn!(count_mock(Some(5)), 1)),
                // No start-up waits for the hashing for the paired clients or the recompilations' first read.
                ra_hash_start_delay_ms: options.ra_hash_start_delay_ms.or(Some(0)),
                recomp_start_delay_ms: options.recomp_start_delay_ms.or(Some(0)),
                ra_kick_delay_ms: options.ra_kick_delay_ms.or(Some(5)),
                ..options
            }),
        );
        self.services.lock().push(service.clone());
        service
    }

    fn create(&self, options: AchievementsOptions) -> AchievementsService {
        self.create_with(options, ExtraDeps::default())
    }

    /// `createService({ steamProgress })`.
    fn create_steam(&self, steam_progress: &Arc<SteamProgressMock>) -> AchievementsService {
        self.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            ..Default::default()
        })
    }

    /// `createService({ steamProgress, steamCount })`.
    fn create_steam_count(
        &self,
        steam_progress: &Arc<SteamProgressMock>,
        steam_count: &Arc<SteamCountMock>,
    ) -> AchievementsService {
        self.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            ..Default::default()
        })
    }

    /// `createService({ steamGame })`.
    fn create_steam_game(&self, steam_game: &Arc<SteamGameMock>) -> AchievementsService {
        self.create(AchievementsOptions {
            steam_game: as_fn!(steam_game, 2),
            ..Default::default()
        })
    }

    /// `library.mergeScan(source, games).newGameIds`.
    fn scan(&self, source: SourceId, games: Vec<ScannedGame>) -> Vec<String> {
        self.library.merge_scan(source, games, None).new_game_ids
    }

    fn scan_steam(&self, games: Vec<ScannedGame>) {
        self.scan(SourceId::Steam, games);
    }

    /// The id of the one new game of a scan.
    fn scan_one(&self, source: SourceId, game: ScannedGame) -> String {
        self.scan(source, vec![game]).remove(0)
    }

    /// A ROM scan entry whose file exists in the temp dir (the hash cache stats it).
    fn rom_of(&self, file: &str, title: &str, system_id: &str) -> ScannedGame {
        let folder = self.dir.path().join("roms");
        std::fs::create_dir_all(&folder).expect("the ROM folder");
        let path = folder.join(file);
        std::fs::write(&path, format!("rom data of {file}")).expect("the ROM");
        let rom_path = path.to_str().expect("a text path");
        serde_json::from_value(json!({
            "source": "rom",
            "externalId": format!("{system_id}/{file}"),
            "platformId": system_id,
            "title": title,
            "romPath": rom_path,
            "launch": { "kind": "emulator", "systemId": system_id, "romPath": rom_path },
            "tracking": { "mode": "spawned" }
        }))
        .expect("a valid ROM")
    }

    fn rom(&self, file: &str, title: &str) -> ScannedGame {
        self.rom_of(file, title, "snes")
    }

    fn add_roms(&self) -> Roms {
        let ids = self.scan(
            SourceId::Rom,
            vec![
                // Matched by hash only: the scanned title matches nothing.
                self.rom("smw.sfc", "SMW Cart Dump"),
                self.rom("Chrono Trigger (USA).sfc", "Chrono Trigger (USA)"),
                self.rom("Mega Man X (USA).sfc", "Mega Man X (USA)"),
                self.rom("Super Metroid (USA).sfc", "Super Metroid (USA)"),
                self.rom("Donkey Kong Country (USA).sfc", "Donkey Kong Country (USA)"),
            ],
        );
        let by_path = |file: &str| {
            ids.iter()
                .find(|id| {
                    self.game(id)
                        .rom_path
                        .is_some_and(|path| path.ends_with(file))
                })
                .expect("the ROM's game")
                .clone()
        };
        Roms {
            smw: by_path("smw.sfc"),
            chrono: by_path("Chrono Trigger (USA).sfc"),
            megaman: by_path("Mega Man X (USA).sfc"),
            metroid: by_path("Super Metroid (USA).sfc"),
            dkc: by_path("Donkey Kong Country (USA).sfc"),
        }
    }

    fn game(&self, id: &str) -> Game {
        self.library.get_game(id).expect("the game")
    }

    /// `(unlocked, total)` of `getGame(id)?.metadata.achievements`.
    fn counts(&self, id: &str) -> Option<(i64, i64)> {
        let counts = self.library.get_game(id)?.metadata.achievements?;
        Some((counts.unlocked, counts.total))
    }

    fn unlocked(&self, id: &str) -> Option<i64> {
        self.counts(id).map(|(unlocked, _)| unlocked)
    }

    /// `getGame(id)?.metadata.sources?.[key]`.
    fn source(&self, id: &str, key: &str) -> Option<String> {
        self.library
            .get_game(id)?
            .metadata
            .sources?
            .get(key)
            .cloned()
    }

    fn ra_source(&self, id: &str) -> Option<String> {
        self.source(id, RA_SOURCE)
    }

    /// `knownWithoutSteamAchievements(getGame(id)!)`.
    fn known(&self, id: &str) -> bool {
        known_without_steam_achievements(&self.game(id))
    }

    /// `library.applyMetadata(id, { metadata }, options)`.
    fn apply(&self, id: &str, metadata: Value, options: ApplyMetadataOptions) {
        self.library
            .apply_metadata(
                id,
                ApplyMetadataUpdate {
                    metadata: Some(serde_json::from_value(metadata).expect("valid metadata")),
                    ..Default::default()
                },
                options,
            )
            .expect("applied");
    }

    /// `library.applyMetadata(id, { metadata }, { overwrite: true, quiet: true })`.
    fn apply_quietly(&self, id: &str, metadata: Value) {
        self.apply(
            id,
            metadata,
            ApplyMetadataOptions {
                overwrite: Some(true),
                quiet: Some(true),
                ..Default::default()
            },
        );
    }

    /// A new metadata match: the game's sources are replaced.
    fn rematch(&self, id: &str, app_id: &str) {
        self.apply(
            id,
            json!({ "sources": { "steam": app_id } }),
            ApplyMetadataOptions {
                overwrite: Some(true),
                replace_sources: Some(true),
                ..Default::default()
            },
        );
    }

    fn patch_settings(&self, patch: impl FnOnce(&mut Settings)) {
        self.settings.mutate(patch);
    }

    fn set_steam_key(&self) {
        self.patch_settings(|s| {
            s.scrapers.steam.api_key = " KEY ".to_string();
            s.scrapers.steam.steam_id64 = STEAM_ID.to_string();
        });
    }

    fn set_ra(&self, username: &str, api_key: &str) {
        self.patch_settings(|s| {
            s.scrapers.retroachievements.username = username.to_string();
            s.scrapers.retroachievements.api_key = api_key.to_string();
        });
    }

    fn set_ra_creds(&self) {
        self.set_ra("Jeremy", "ra-key");
    }

    fn changed(&self) -> Vec<Vec<String>> {
        self.changed.lock().clone()
    }

    /// `changed = []`.
    fn clear_changed(&self) {
        self.changed.lock().clear();
    }

    fn status_states(&self) -> Vec<&'static str> {
        self.statuses
            .lock()
            .iter()
            .map(|status| status.state.as_str())
            .collect()
    }

    fn last_status(&self) -> RetroAchievementsStatus {
        self.statuses.lock().last().cloned().expect("a status")
    }

    fn any_status(&self, wanted: impl Fn(&RetroAchievementsStatus) -> bool) -> bool {
        self.statuses.lock().iter().any(wanted)
    }

    fn warned(&self, text: &str) -> bool {
        self.warnings.lock().iter().any(|line| line.contains(text))
    }

    /// `<cacheDir>`.
    fn cache_dir(&self) -> PathBuf {
        self.dir.path().join("achievements")
    }

    fn cache_file(&self, name: &str) -> PathBuf {
        self.cache_dir().join(name)
    }

    fn read_cache(&self, name: &str) -> Value {
        read_json(&self.cache_file(name)).expect("the cache file")
    }

    fn write_cache(&self, name: &str, value: &Value) {
        std::fs::create_dir_all(self.cache_dir()).expect("the cache folder");
        std::fs::write(self.cache_file(name), value.to_string()).expect("written");
    }

    /// steam-scans.json.
    fn steam_record(&self) -> Value {
        self.read_cache("steam-scans.json")
    }

    /// ra-scans.json.
    fn ra_record(&self) -> Value {
        self.read_cache("ra-scans.json")
    }
}

fn read_json(file: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for service in self.services.lock().drain(..) {
            service.dispose();
        }
        set_fetch_for_tests(None);
        set_clock_for_tests(None);
        if !std::thread::panicking() {
            assert_eq!(self.fetches.load(Ordering::SeqCst), 0, "a network call");
        }
    }
}

/// RetroAchievements fakes answering from the fixtures; overridable per test.
struct RaFakes {
    ra_profile: Arc<RaProfileMock>,
    ra_game_list: Arc<RaGameListMock>,
    ra_completion: Arc<RaCompletionMock>,
    ra_game: Arc<RaGameMock>,
    hash_rom: Arc<HashRomMock>,
}

fn rom_hash_of(path: &Path) -> Option<String> {
    if path.file_name().is_some_and(|name| name == "smw.sfc") {
        text("aaa111")
    } else {
        text("ffff00")
    }
}

impl Default for RaFakes {
    fn default() -> Self {
        RaFakes {
            ra_profile: Mock::new(|_| {
                Ok(Some(RaProfile {
                    user: "Jeremy".to_string(),
                    avatar: None,
                    points: 1234,
                    softcore_points: 56,
                }))
            }),
            ra_game_list: Mock::new(|_| Ok(snes_games())),
            ra_completion: Mock::new(|_| {
                Ok(vec![RaProgress {
                    game_id: 319,
                    unlocked: 20,
                    unlocked_hardcore: 10,
                    total: 77,
                }])
            }),
            ra_game: Mock::new(|(id, _)| {
                Ok(Some(if id == 319 {
                    ra_info(21, 77)
                } else {
                    ra_info(0, 96)
                }))
            }),
            hash_rom: Mock::new(|(path, _): (PathBuf, u32)| Ok(rom_hash_of(&path))),
        }
    }
}

impl RaFakes {
    fn options(&self) -> AchievementsOptions {
        AchievementsOptions {
            ra_profile: as_fn!(self.ra_profile, 1),
            ra_game_list: as_fn!(self.ra_game_list, 2),
            ra_completion: as_fn!(self.ra_completion, 1),
            ra_game: as_fn!(self.ra_game, 2),
            hash_rom: as_fn!(self.hash_rom, 2),
            ..Default::default()
        }
    }

    /// `{ ...fakes, raRecent }`.
    fn with_recent(&self, ra_recent: &Arc<RaRecentMock>) -> AchievementsOptions {
        AchievementsOptions {
            ra_recent: as_fn!(ra_recent, 1),
            ..self.options()
        }
    }
}

fn recent_none() -> Arc<RaRecentMock> {
    Mock::new(|_| Ok(Vec::new()))
}

/// The status is `{ state: 'signed-out', revision: any }` and nothing more.
fn assert_signed_out(status: &RetroAchievementsStatus) {
    let value = serde_json::to_value(status).expect("json");
    let fields = value.as_object().expect("an object");
    let names: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(sorted(names), ["revision", "state"]);
    assert_eq!(value["state"], "signed-out");
}

// ---------------------------------------------------------------------------
// Steam
// ---------------------------------------------------------------------------

mod sync_steam {
    use super::*;

    #[tokio::test]
    async fn does_nothing_without_a_settings_key_or_a_signed_in_account() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.clear_changed();
        let steam_progress = progress_mock(&[]);
        let svc = fx.create_steam(&steam_progress);
        svc.sync_steam().await;
        // An account that has no token stored is no credential either.
        svc.use_steam_account(no_token());
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        assert_eq!(fx.counts("steam:620"), None);
        assert!(fx.changed().is_empty());
    }

    #[tokio::test]
    async fn writes_counts_for_every_game_with_a_steam_app_id_using_the_settings_key_in_one_event()
    {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal(), tf2()]);
        fx.scan(SourceId::Epic, vec![epic_with_appid(), epic_no_appid()]);
        fx.scan(SourceId::Rom, vec![fx.rom("smw.sfc", "Super Mario World")]);
        fx.clear_changed();
        fx.set_steam_key();
        let answers = Arc::new(Mutex::new(progress(&[
            (620, 3, 51),
            (440, 0, 0),
            (1145360, 49, 49),
        ])));
        let steam_progress: Arc<SteamProgressMock> = {
            let answers = answers.clone();
            Mock::new(move |_| Ok(answers.lock().clone()))
        };
        let svc = fx.create_steam(&steam_progress);
        svc.sync_steam().await;

        assert_eq!(steam_progress.count(), 1);
        let (app_ids, credential) = steam_progress.calls().remove(0);
        assert_eq!(sorted(app_ids), [440, 620, 1145360]);
        assert_eq!(credential, key_credential());
        assert_eq!(fx.counts("steam:620"), Some((3, 51)));
        assert_eq!(fx.counts("epic:hades"), Some((49, 49)));
        // No achievements at all: nothing to show.
        assert_eq!(fx.counts("steam:440"), None);
        assert_eq!(fx.counts("epic:fortnite"), None);
        let changed = fx.changed();
        assert_eq!(changed.len(), 1);
        assert_eq!(sorted(changed[0].clone()), ["epic:hades", "steam:620"]);

        // Nothing was played since: nothing is read again.
        let updated_at = || {
            fx.game("steam:620")
                .metadata
                .achievements
                .map(|achievements| achievements.updated_at)
        };
        let before = updated_at();
        assert!(before.is_some());
        sleep(5).await;
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(fx.changed().len(), 1);
        assert_eq!(updated_at(), before);

        // A PlayOut session of one game ended: that game alone is read again, and its changed count written.
        answers.lock().insert(
            620,
            SteamProgress {
                unlocked: 4,
                total: 51,
            },
        );
        svc.steam_played("steam:620", &iso_now());
        until(|| fx.unlocked("steam:620") == Some(4)).await;
        assert_eq!(steam_progress.count(), 2);
        assert_eq!(steam_progress.calls()[1].0, [620]);
        // The event follows the write.
        until(|| fx.changed().len() > 1).await;
        assert_eq!(fx.changed(), [changed[0].clone(), strings(&["steam:620"])]);
    }

    #[tokio::test]
    async fn uses_the_signed_in_accounts_access_token_without_a_settings_key() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let account = refreshing_account();
        let steam_progress = progress_mock(&[(620, 1, 51)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(account_fn(&account));
        svc.sync_steam().await;
        assert_eq!(account.calls(), [false]);
        assert_eq!(
            steam_progress.calls()[0].1,
            token_credential(STEAM_ID, "stored")
        );
        assert_eq!(fx.counts("steam:620"), Some((1, 51)));
    }

    #[tokio::test]
    async fn mints_a_new_access_token_once_when_steam_refuses_the_stored_one() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let account = refreshing_account();
        let steam_progress: Arc<SteamProgressMock> = Mock::new(|(_, credential)| {
            if credential == token_credential(STEAM_ID, "stored") {
                return Err(steam_auth_error());
            }
            Ok(progress(&[(620, 2, 51)]))
        });
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(account_fn(&account));
        svc.sync_steam().await;
        assert_eq!(account.calls(), [false, true]);
        assert_eq!(steam_progress.count(), 2);
        assert_eq!(fx.unlocked("steam:620"), Some(2));

        // Refused again with the fresh token: given up (no third try), nothing written, nothing thrown. (The sign-out
        // takes the counts off and makes the game due again.)
        svc.steam_signed_out();
        account.clear();
        steam_progress.clear();
        steam_progress.set(|_| Err(steam_auth_error()));
        svc.sync_steam().await;
        assert_eq!(account.calls(), [false, true]);
        assert_eq!(steam_progress.count(), 2);
        assert_eq!(fx.counts("steam:620"), None);
    }

    #[tokio::test]
    async fn reads_the_library_with_the_signed_in_account_before_the_settings_key_a_hundred_games_per_request(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_progress = progress_mock(&[(620, 7, 51)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let credentials: Vec<SteamCredential> =
            steam_progress.calls().into_iter().map(|c| c.1).collect();
        assert_eq!(credentials, [token_credential(STEAM_ID, "stored")]);
        assert_eq!(fx.unlocked("steam:620"), Some(7));
    }

    #[tokio::test]
    async fn falls_back_to_the_settings_key_a_few_games_per_request_when_steam_refuses_the_signed_in_account(
    ) {
        let fx = Fixture::new().await;
        let app_ids: Vec<i64> = (1000..1010).collect();
        fx.scan_steam(
            app_ids
                .iter()
                .map(|id| steam_app(*id, &format!("G{}", id - 1000)))
                .collect(),
        );
        fx.set_steam_key();
        let steam_progress: Arc<SteamProgressMock> =
            Mock::new(|(ids, credential): (Vec<i64>, SteamCredential)| {
                if !is_key(&credential) {
                    return Err(steam_auth_error());
                }
                Ok(progress_of_all(&ids, 1, 9))
            });
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let key_calls: Vec<usize> = steam_progress
            .calls()
            .iter()
            .filter(|(_, credential)| is_key(credential))
            .map(|(ids, _)| ids.len())
            .collect();
        assert_eq!(key_calls, [KEY_PROGRESS_BATCH, 10 - KEY_PROGRESS_BATCH]);
        for id in app_ids {
            assert_eq!(
                fx.counts(&format!("steam:{id}")).map(|(_, total)| total),
                Some(9)
            );
        }
    }

    #[tokio::test]
    async fn syncs_again_once_a_new_settings_key_settles() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = progress_mock(&[(620, 5, 51)]);
        fx.create_steam(&steam_progress);
        fx.set_steam_key();
        until(|| fx.counts("steam:620").is_some()).await;
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(fx.unlocked("steam:620"), Some(5));
    }
}

// ---------------------------------------------------------------------------
// RetroAchievements
// ---------------------------------------------------------------------------

mod sync_retro_account {
    use super::*;

    #[tokio::test]
    async fn reports_signed_out_without_a_username_and_key() {
        let fx = Fixture::new().await;
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        assert_signed_out(&svc.retro_status());
        fx.set_ra("Jeremy", "   ");
        assert_signed_out(&svc.sync_retro().await);
        assert_eq!(fakes.ra_profile.count(), 0);
        assert_signed_out(&fx.last_status());
    }

    #[tokio::test]
    async fn reports_invalid_when_retroachievements_rejects_the_key_or_has_no_such_user() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fakes = RaFakes {
            ra_profile: Mock::new(|_| Err(RaAuthError::new().into())),
            ..Default::default()
        };
        let svc = fx.create(fakes.options());
        let rejected = svc.sync_retro().await;
        assert_eq!(rejected.state, RetroAchievementsStatusState::Invalid);
        assert!(rejected.message.is_some_and(|m| m.contains("rejected")));
        assert_eq!(fakes.ra_game_list.count(), 0);
        assert_eq!(fx.status_states(), ["checking", "invalid"]);
        svc.dispose();

        let nobody = fx.create(
            RaFakes {
                ra_profile: Mock::new(|_| Ok(None)),
                ..Default::default()
            }
            .options(),
        );
        let unknown = nobody.sync_retro().await;
        assert_eq!(unknown.state, RetroAchievementsStatusState::Invalid);
        assert!(unknown
            .message
            .as_ref()
            .is_some_and(|m| m.contains("\"Jeremy\"")));
        assert_eq!(nobody.retro_status(), unknown);
    }

    #[tokio::test]
    async fn reports_error_when_retroachievements_cannot_be_reached() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let svc = fx.create(
            RaFakes {
                ra_profile: Mock::new(|_| Err(anyhow::anyhow!("ECONNRESET"))),
                ..Default::default()
            }
            .options(),
        );
        let result = svc.sync_retro().await;
        assert_eq!(result.state, RetroAchievementsStatusState::Error);
        assert!(result.message.is_some_and(|m| m.contains("ECONNRESET")));
    }
}

mod sync_retro_roms {
    use super::*;

    #[tokio::test]
    async fn matches_roms_by_hash_and_by_unique_title_and_writes_their_counts() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.scan_steam(vec![portal()]);
        fx.clear_changed();
        fx.set_ra(" Jeremy ", " ra-key ");
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        let status = svc.sync_retro().await;

        assert!(fakes.ra_profile.calls().contains(&ra_creds()));
        assert!(fakes.ra_game_list.calls().contains(&(3, ra_creds())));
        assert_eq!(fakes.ra_completion.count(), 1);
        assert_eq!(fakes.hash_rom.count(), 5);

        // Hash match, never played: the game's own achievement count with nothing unlocked.
        assert_eq!(fx.counts(&ids.smw), Some((0, 96)));
        assert_eq!(fx.ra_source(&ids.smw), text("228"));
        // Title match with progress.
        assert_eq!(fx.counts(&ids.chrono), Some((20, 77)));
        assert_eq!(fx.ra_source(&ids.chrono), text("319"));
        // Two games share the title; only a hack has the other: neither is guessed. Their hashes are in no game of the
        // whole list (only games with achievements are listed): they have none, and are marked so.
        assert_eq!(fx.counts(&ids.megaman), None);
        assert_eq!(fx.counts(&ids.metroid), None);
        assert_eq!(fx.ra_source(&ids.megaman), text(RA_NONE));
        assert_eq!(fx.ra_source(&ids.metroid), text(RA_NONE));
        // Matched, but a set without achievements: no counts, marked as without achievements.
        assert_eq!(fx.counts(&ids.dkc), None);
        assert_eq!(fx.ra_source(&ids.dkc), text(RA_NONE));
        assert_eq!(fx.counts("steam:620"), None);

        let changed = fx.changed();
        assert_eq!(changed.len(), 1);
        assert_eq!(sorted(changed[0].clone()), sorted(ids.all()));
        assert_eq!(status.state, RetroAchievementsStatusState::SignedIn);
        assert_eq!(status.user, text("Jeremy"));
        assert_eq!(status.points, Some(1234));
        assert_eq!(status.softcore_points, Some(56));
        assert_eq!(status.roms, Some(5));
        assert_eq!(status.matched, Some(3));
        assert!(status.synced_at.as_ref().is_some_and(|at| !at.is_empty()));
        assert_eq!(svc.retro_status(), status);
        assert_eq!(fx.last_status(), status);
        assert_eq!(fx.status_states(), ["checking", "checking", "signed-in"]);
    }

    #[tokio::test]
    async fn skips_the_completion_request_when_no_rom_matched() {
        let fx = Fixture::new().await;
        fx.scan(
            SourceId::Rom,
            vec![fx.rom("Unknown Thing (USA).sfc", "Unknown Thing")],
        );
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let status = fx.create(fakes.options()).sync_retro().await;
        assert_eq!(status.state, RetroAchievementsStatusState::SignedIn);
        assert_eq!((status.roms, status.matched), (Some(1), Some(0)));
        assert_eq!(fakes.ra_completion.count(), 0);
    }

    #[tokio::test]
    async fn clears_the_rom_counts_when_the_credentials_are_cleared() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.scan_steam(vec![portal()]);
        fx.apply(
            "steam:620",
            json!({ "achievements": { "unlocked": 1, "total": 2, "updatedAt": "x" } }),
            ApplyMetadataOptions {
                quiet: Some(true),
                ..Default::default()
            },
        );
        fx.set_ra_creds();
        let svc = fx.create(RaFakes::default().options());
        svc.sync_retro().await;
        fx.clear_changed();

        fx.set_ra("", "");
        until(|| svc.retro_status().state == RetroAchievementsStatusState::SignedOut).await;
        for id in [&ids.smw, &ids.chrono] {
            assert_eq!(fx.counts(id), None);
            assert_eq!(fx.ra_source(id), None);
        }
        // Steam's counts are not RetroAchievements' to clear.
        assert_eq!(fx.unlocked("steam:620"), Some(1));
        assert_eq!(fx.ra_source(&ids.dkc), None);
        let changed = fx.changed();
        assert_eq!(changed.len(), 1);
        assert_eq!(sorted(changed[0].clone()), sorted(ids.all()));
    }

    #[tokio::test]
    async fn marks_no_rom_without_achievements_from_a_failed_list_or_a_title_only_miss_and_replaces_a_mark_once_matched(
    ) {
        let fx = Fixture::new().await;
        // Disc systems are matched by title only: a miss there says nothing.
        let disc = fx.scan_one(
            SourceId::Rom,
            fx.rom_of("Unknown Disc (USA).cue", "Unknown Disc", "psx"),
        );
        let ids = fx.add_roms();
        fx.set_ra_creds();
        // The SNES list fails with nothing cached: nothing is known.
        let failing = RaFakes {
            ra_game_list: Mock::new(|(console_id, _)| {
                if console_id == 3 {
                    Err(anyhow::anyhow!("timeout"))
                } else {
                    Ok(Vec::new())
                }
            }),
            ..Default::default()
        };
        let svc = fx.create(failing.options());
        svc.sync_retro().await;
        for id in ids.all().iter().chain([&disc]) {
            assert_eq!(fx.ra_source(id), None);
        }
        svc.dispose();

        // A whole list: the hash misses are marked; the disc's title-only miss is not.
        let whole = fx.create(RaFakes::default().options());
        whole.sync_retro().await;
        assert_eq!(fx.ra_source(&ids.megaman), text(RA_NONE));
        assert_eq!(fx.ra_source(&disc), None);
        whole.dispose();

        // The ROM's hash is now known (a new set): the mark goes and its counts come.
        let known = RaFakes {
            ra_game_list: Mock::new(|_| {
                let mut games = snes_games();
                games.push(ra_game(700, "Mega Man X (Rev 1)", 40, &["ffff00"]));
                Ok(games)
            }),
            ..Default::default()
        };
        let _ = std::fs::remove_file(fx.cache_file("games-3.json"));
        fx.create(known.options()).sync_retro().await;
        assert_eq!(fx.ra_source(&ids.megaman), text("700"));
        assert_eq!(fx.counts(&ids.megaman).map(|(_, total)| total), Some(40));
    }

    #[tokio::test]
    async fn marks_no_zipped_rom_another_file_in_the_zip_may_give_the_hash_and_trusts_a_cached_list_for_a_day_only(
    ) {
        let fx = Fixture::new().await;
        let zipped = fx.scan_one(
            SourceId::Rom,
            fx.rom("Some Game (USA).zip", "Some Game (USA)"),
        );
        let ids = fx.add_roms();
        fx.set_ra_creds();
        // A list cached two days ago: still used, but a ROM missing from it is not marked.
        fx.write_cache(
            "games-3.json",
            &json!({
                "fetchedAt": date_now() - 2 * 24 * 60 * 60 * 1000,
                "games": snes_games()
            }),
        );
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        svc.sync_retro().await;
        assert_eq!(fakes.ra_game_list.count(), 0);
        assert_eq!(fx.ra_source(&ids.smw), text("228"));
        assert_eq!(fx.ra_source(&ids.megaman), None);
        // The zero-achievement match is certain whatever the list's age.
        assert_eq!(fx.ra_source(&ids.dkc), text(RA_NONE));
        svc.dispose();

        // A fresh list: the plain ROM's miss is marked, the zip's is not.
        let _ = std::fs::remove_file(fx.cache_file("games-3.json"));
        fx.create(RaFakes::default().options()).sync_retro().await;
        assert_eq!(fx.ra_source(&ids.megaman), text(RA_NONE));
        assert_eq!(fx.ra_source(&zipped), None);
    }

    #[tokio::test]
    async fn reuses_the_cached_game_list_and_rom_hashes_and_doesnt_rewrite_unchanged_counts() {
        let fx = Fixture::new().await;
        fx.add_roms();
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        svc.sync_retro().await;
        fx.clear_changed();
        let second = svc.sync_retro().await;
        assert_eq!(second.state, RetroAchievementsStatusState::SignedIn);
        assert_eq!(second.matched, Some(3));
        assert_eq!(fakes.ra_game_list.count(), 1);
        assert_eq!(fakes.hash_rom.count(), 5);
        assert!(fx.changed().is_empty());
        svc.dispose();

        // The list survives in <cacheDir> for the next run; so do the hashes.
        let cached: Vec<RaGame> =
            serde_json::from_value(fx.read_cache("games-3.json")["games"].clone())
                .expect("the games");
        let id_of = |g: &RaGame| g.id;
        assert_eq!(
            cached.iter().map(id_of).collect::<Vec<_>>(),
            snes_games().iter().map(id_of).collect::<Vec<_>>()
        );
        let next = RaFakes::default();
        fx.create(next.options()).sync_retro().await;
        assert_eq!(next.ra_game_list.count(), 0);
        assert_eq!(next.hash_rom.count(), 0);
    }

    #[tokio::test]
    async fn reports_invalid_when_the_key_is_refused_during_the_game_list() {
        let fx = Fixture::new().await;
        fx.add_roms();
        fx.set_ra_creds();
        let fakes = RaFakes {
            ra_game_list: Mock::new(|_| Err(RaAuthError::new().into())),
            ..Default::default()
        };
        let status = fx.create(fakes.options()).sync_retro().await;
        assert_eq!(status.state, RetroAchievementsStatusState::Invalid);
    }
}

// ---------------------------------------------------------------------------
// One game
// ---------------------------------------------------------------------------

mod get {
    use super::*;

    #[tokio::test]
    async fn loads_a_roms_list_by_its_stored_retroachievements_id_or_matches_it_first() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        fx.apply(
            &ids.smw,
            json!({ "sources": { (RA_SOURCE): "228" } }),
            ApplyMetadataOptions::default(),
        );
        fx.clear_changed();

        let smw = svc.get(&ids.smw).await;
        assert_eq!(smw, Some(ra_info(0, 96)));
        assert!(fakes.ra_game.calls().contains(&(228, ra_creds())));
        assert_eq!(fakes.ra_game_list.count(), 0);

        // No stored id: matched by title, then the counts and the id are written.
        let chrono = svc.get(&ids.chrono).await.expect("the list");
        assert_eq!((chrono.unlocked, chrono.total), (21, 77));
        assert_eq!(fakes.ra_game.calls().last(), Some(&(319, ra_creds())));
        assert_eq!(fx.counts(&ids.chrono), Some((21, 77)));
        assert_eq!(fx.ra_source(&ids.chrono), text("319"));
        assert!(fx.changed().contains(&vec![ids.chrono.clone()]));

        // Unmatched: null, no list request.
        fakes.ra_game.clear();
        assert_eq!(svc.get(&ids.megaman).await, None);
        assert_eq!(fakes.ra_game.count(), 0);
        assert_eq!(svc.get("nope:1").await, None);
    }

    #[tokio::test]
    async fn returns_null_for_a_rom_when_signed_out() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        let fakes = RaFakes::default();
        assert_eq!(fx.create(fakes.options()).get(&ids.smw).await, None);
        assert_eq!(fakes.ra_game.count(), 0);
    }

    #[tokio::test]
    async fn loads_a_steam_games_list_and_caches_it_for_ten_minutes() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.scan(SourceId::Epic, vec![epic_no_appid()]);
        fx.set_steam_key();
        let steam_game = game_mock(Some(list_info(4, 51)));
        let svc = fx.create_steam_game(&steam_game);
        let now = date_now();
        set_clock_for_tests(Some(now));

        assert_eq!(svc.get("steam:620").await, Some(list_info(4, 51)));
        assert!(steam_game.calls().contains(&(620, key_credential())));
        assert_eq!(fx.counts("steam:620"), Some((4, 51)));
        set_clock_for_tests(Some(now + 9 * 60 * 1000));
        svc.get("steam:620").await;
        assert_eq!(steam_game.count(), 1);
        set_clock_for_tests(Some(now + 10 * 60 * 1000 + 1));
        svc.get("steam:620").await;
        assert_eq!(steam_game.count(), 2);

        // No app id: nothing to ask Steam about.
        assert_eq!(svc.get("epic:fortnite").await, None);
        assert_eq!(steam_game.count(), 2);
    }

    #[tokio::test]
    async fn shares_one_request_between_concurrent_opens() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_game: Arc<SteamGameMock> = Mock::with(later(|_| async {
            sleep(10).await;
            Ok(Some(list_info(1, 51)))
        }));
        let svc = fx.create_steam_game(&steam_game);
        let (a, b) = tokio::join!(svc.get("steam:620"), svc.get("steam:620"));
        assert_eq!(a, Some(list_info(1, 51)));
        assert_eq!(a, b);
        assert_eq!(steam_game.count(), 1);
    }

    #[tokio::test]
    async fn does_not_cache_a_failed_load() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_game = game_mock(Some(list_info(2, 51)));
        steam_game.push_once(at_once(|_| Err(anyhow::anyhow!("HTTP 500"))));
        let svc = fx.create_steam_game(&steam_game);
        assert_eq!(svc.get("steam:620").await, None);
        assert_eq!(
            svc.get("steam:620").await.map(|info| info.unlocked),
            Some(2)
        );
        assert_eq!(steam_game.count(), 2);
        assert!(fx.warned("HTTP 500"));
    }
}

mod steam_account_changes {
    use super::*;

    #[tokio::test]
    async fn prefers_the_signed_in_account_over_a_settings_key_for_another_steamid64() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_progress = progress_mock(&[(620, 9, 51)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token_for("76561190000000000"));
        svc.sync_steam().await;
        let credentials: Vec<SteamCredential> =
            steam_progress.calls().into_iter().map(|c| c.1).collect();
        assert_eq!(
            credentials,
            [token_credential("76561190000000000", "stored")]
        );
    }

    #[tokio::test]
    async fn tries_the_accounts_token_when_the_settings_key_finds_no_list_a_private_profile_a_revoked_key(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_game: Arc<SteamGameMock> =
            Mock::new(|(_, credential)| Ok((!is_key(&credential)).then(|| list_info(3, 51))));
        let svc = fx.create_steam_game(&steam_game);
        svc.use_steam_account(token());
        assert_eq!(
            svc.get("steam:620").await.map(|info| info.unlocked),
            Some(3)
        );
        assert_eq!(steam_game.count(), 2);
    }

    #[tokio::test]
    async fn asks_again_after_a_sign_in_instead_of_keeping_an_empty_answer() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_game = game_mock(Some(list_info(5, 51)));
        let svc = fx.create_steam_game(&steam_game);
        // Signed out: nothing to read with.
        assert_eq!(svc.get("steam:620").await, None);
        svc.use_steam_account(token());
        assert_eq!(
            svc.get("steam:620").await.map(|info| info.unlocked),
            Some(5)
        );
    }

    #[tokio::test]
    async fn clears_the_steam_counts_on_sign_out_and_drops_a_sync_that_was_still_running() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let gate = Arc::new(tokio::sync::Notify::new());
        let steam_progress = progress_mock(&[]);
        steam_progress.push_once(at_once(|_| Ok(progress(&[(620, 2, 51)]))));
        steam_progress.push_once(later({
            let gate = gate.clone();
            move |_| {
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    Ok(progress(&[(440, 8, 51)]))
                }
            }
        }));
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(fx.unlocked("steam:620"), Some(2));

        // A game added since is read; the account signs out meanwhile.
        fx.scan_steam(vec![portal(), tf2()]);
        let running = tokio::spawn({
            let svc = svc.clone();
            async move { svc.sync_steam().await }
        });
        until(|| steam_progress.count() == 2).await;
        assert_eq!(steam_progress.calls()[1].0, [440]);
        svc.steam_signed_out();
        assert_eq!(fx.counts("steam:620"), None);
        gate.notify_one();
        running.await.expect("the sync ends");
        assert_eq!(fx.counts("steam:620"), None);
        assert_eq!(fx.counts("steam:440"), None);
    }

    #[tokio::test]
    async fn reads_the_counts_again_with_the_settings_key_after_a_sign_out() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_progress = progress_mock(&[(620, 2, 51)]);
        let svc = fx.create_steam(&steam_progress);
        svc.sync_steam().await;
        svc.steam_signed_out();
        until(|| fx.unlocked("steam:620") == Some(2)).await;
        assert_eq!(steam_progress.count(), 2);
    }
}

mod retroachievements_robustness {
    use super::*;

    /// Not in the original's tests: a file's time has a fraction of a millisecond, and must be known again once it went
    /// through rom-hashes.json (written here, or by the Electron version).
    #[tokio::test]
    async fn knows_a_hashed_rom_again_after_a_restart_whatever_its_files_time() {
        let fx = Fixture::new().await;
        let roms: Vec<ScannedGame> = (0..60u64)
            .map(|i| {
                let name = format!("Rom {i}.sfc");
                let rom = fx.rom(&name, &format!("Rom {i}"));
                let at = std::time::UNIX_EPOCH
                    + Duration::new(
                        1_600_000_000 + i * 1_237_000,
                        ((i * 79_190_100 + 123_456_700) % 1_000_000_000) as u32,
                    );
                std::fs::File::options()
                    .write(true)
                    .open(fx.dir.path().join("roms").join(&name))
                    .and_then(|file| file.set_modified(at))
                    .expect("the file's time");
                rom
            })
            .collect();
        fx.scan(SourceId::Rom, roms);
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        svc.sync_retro().await;
        assert_eq!(fakes.hash_rom.count(), 60);
        svc.dispose();
        let next = RaFakes::default();
        fx.create(next.options()).sync_retro().await;
        assert_eq!(next.hash_rom.count(), 0);
    }

    #[tokio::test]
    async fn hashes_a_rom_again_next_time_when_reading_it_failed() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        fakes
            .hash_rom
            .push_once(at_once(|_| Err(anyhow::anyhow!("EBUSY"))));
        let svc = fx.create(fakes.options());
        svc.sync_retro().await;
        svc.sync_retro().await;
        // Five ROMs hashed once; the one that failed is hashed again, the others come from the cache.
        assert_eq!(fakes.hash_rom.count(), 6);
        assert_eq!(fx.ra_source(&ids.smw), text("228"));
    }

    #[tokio::test]
    async fn downloads_a_console_list_once_when_a_game_opens_during_a_sync() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.set_ra_creds();
        let fakes = RaFakes {
            ra_game_list: Mock::with(later(|_| async {
                sleep(20).await;
                Ok(snes_games())
            })),
            ..Default::default()
        };
        let svc = fx.create(fakes.options());
        tokio::join!(svc.sync_retro(), svc.get(&ids.chrono));
        assert_eq!(fakes.ra_game_list.count(), 1);
    }

    #[tokio::test]
    async fn reports_a_higher_revision_after_the_credentials_change() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let svc = fx.create(RaFakes::default().options());
        let first = svc.sync_retro().await;
        fx.set_ra("Other", "other-key");
        until(|| {
            fx.any_status(|s| {
                s.revision > first.revision && s.state != RetroAchievementsStatusState::Checking
            })
        })
        .await;
        assert!(svc.retro_status().revision > first.revision);
    }
}

mod credential_changes_mid_flight {
    use super::*;

    #[tokio::test]
    async fn clears_the_steam_counts_when_the_settings_key_is_removed_and_nothing_else_signs_in() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.set_steam_key();
        let steam_progress = progress_mock(&[(620, 2, 51)]);
        let svc = fx.create_steam(&steam_progress);
        svc.sync_steam().await;
        assert_eq!(fx.unlocked("steam:620"), Some(2));
        fx.patch_settings(|s| s.scrapers.steam.api_key = String::new());
        assert_eq!(fx.counts("steam:620"), None);
        sleep(30).await;
        assert_eq!(steam_progress.count(), 1);
    }

    #[tokio::test]
    async fn drops_a_roms_list_that_arrives_after_the_retroachievements_account_was_cleared() {
        let fx = Fixture::new().await;
        let ids = fx.add_roms();
        fx.set_ra_creds();
        let gate = Arc::new(tokio::sync::Notify::new());
        let fakes = RaFakes {
            ra_game: Mock::with(later({
                let gate = gate.clone();
                move |_| {
                    let gate = gate.clone();
                    async move {
                        gate.notified().await;
                        Ok(Some(ra_info(5, 77)))
                    }
                }
            })),
            ..Default::default()
        };
        let svc = fx.create(fakes.options());
        let pending = tokio::spawn({
            let (svc, chrono) = (svc.clone(), ids.chrono.clone());
            async move { svc.get(&chrono).await }
        });
        until(|| fakes.ra_game.count() == 1).await;
        fx.set_ra("", "");
        gate.notify_one();
        assert_eq!(pending.await.expect("the read ends"), None);
        assert_eq!(fx.counts(&ids.chrono), None);
    }
}

// ---------------------------------------------------------------------------
// Recompilations
// ---------------------------------------------------------------------------

mod recompilation_achievements {
    use super::*;

    const RECOMP: &str = "github:someone/game-recomp";

    struct FakeRecomp {
        read: Arc<RecompReadMock>,
        played: Mutex<Vec<String>>,
    }

    impl FakeRecomp {
        fn new(read: &Arc<RecompReadMock>) -> Arc<Self> {
            Arc::new(FakeRecomp {
                read: read.clone(),
                played: Mutex::new(Vec::new()),
            })
        }

        fn was_played(&self, recomp_id: &str) -> bool {
            self.played.lock().iter().any(|id| id == recomp_id)
        }
    }

    #[async_trait]
    impl RecompAchievementsReader for FakeRecomp {
        async fn read(
            &self,
            game: &Game,
            recomp_id: &str,
        ) -> anyhow::Result<Option<AchievementsInfo>> {
            self.read
                .call((game.id.clone(), recomp_id.to_string()))
                .await
        }

        fn played(&self, recomp_id: &str) {
            self.played.lock().push(recomp_id.to_string());
        }
    }

    /// A disc image card whose installed recompilation Play starts; `readable` = PlayOut reads its achievements.
    fn recomp_card_of(fx: &Fixture, system_id: &str, readable: bool) -> String {
        let id = fx.scan_one(
            SourceId::Rom,
            fx.rom_of(&format!("game-{system_id}.iso"), "Some Game", system_id),
        );
        let mut recomp = json!({
            "titleKey": format!("{system_id}:some game"),
            "count": 1,
            "installed": [RECOMP],
            "preferred": RECOMP,
            "updatedAt": iso_now()
        });
        if readable {
            recomp["achievements"] = json!([RECOMP]);
        }
        fx.apply_quietly(&id, json!({ "recomp": recomp }));
        id
    }

    fn recomp_card(fx: &Fixture, system_id: &str) -> String {
        recomp_card_of(fx, system_id, true)
    }

    fn recomp_info(unlocked: i64, total: i64) -> AchievementsInfo {
        AchievementsInfo {
            points: Some(AchievementsInfoPoints {
                earned: unlocked * 10,
                total: total * 10,
            }),
            ..provided(AchievementsProvider::Recomp, unlocked, total)
        }
    }

    /// `vi.fn(async () => recompInfo(unlocked, total))`.
    fn read_mock(unlocked: i64, total: i64) -> Arc<RecompReadMock> {
        Mock::new(move |_| Ok(Some(recomp_info(unlocked, total))))
    }

    /// The card's recompilation with nothing installed any more.
    fn uninstall(fx: &Fixture, id: &str, keep_achievements: bool) {
        let recomp = fx.game(id).metadata.recomp.expect("the recompilation");
        let mut recomp = serde_json::to_value(recomp).expect("json");
        recomp["installed"] = json!([]);
        if !keep_achievements {
            recomp
                .as_object_mut()
                .expect("an object")
                .shift_remove("achievements");
        }
        fx.apply_quietly(id, json!({ "recomp": recomp }));
    }

    #[tokio::test]
    async fn reads_the_recompilation_play_starts_before_retroachievements_and_writes_its_counts() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let id = recomp_card(&fx, "snes");
        let fakes = RaFakes::default();
        let read = read_mock(2, 5);
        let svc = fx.create(fakes.options());
        svc.use_recomp(FakeRecomp::new(&read));
        fx.clear_changed();
        let info = svc.get(&id).await;
        assert_eq!(
            info.and_then(|info| info.provider),
            Some(AchievementsProvider::Recomp)
        );
        assert_eq!(read.calls(), [(id.clone(), RECOMP.to_string())]);
        assert_eq!(fakes.ra_game.count(), 0);
        assert_eq!(fx.counts(&id), Some((2, 5)));
        assert_eq!(fx.source(&id, RECOMP_ACHIEVEMENTS_SOURCE), text(RECOMP));
        assert_eq!(fx.changed(), [vec![id.clone()]]);
        // Kept a few minutes: the next open does not read again.
        svc.get(&id).await;
        assert_eq!(read.count(), 1);
    }

    #[tokio::test]
    async fn keeps_retroachievements_for_a_recompilation_playout_cannot_read_achievements_of() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let id = recomp_card_of(&fx, "snes", false);
        fx.apply_quietly(&id, json!({ "sources": { (RA_SOURCE): "319" } }));
        let fakes = RaFakes::default();
        let read = read_mock(1, 1);
        let svc = fx.create(fakes.options());
        svc.use_recomp(FakeRecomp::new(&read));
        assert_eq!(
            svc.get(&id).await.and_then(|info| info.provider),
            Some(AchievementsProvider::Retroachievements)
        );
        assert_eq!(read.count(), 0);
    }

    #[tokio::test]
    async fn writes_no_counts_when_only_the_unlocks_could_be_read_and_nothing_without_a_reader() {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let svc = fx.create(AchievementsOptions::default());
        assert_eq!(svc.get(&id).await, None);
        svc.use_recomp(FakeRecomp::new(&Mock::new(|_| {
            Ok(Some(provided(AchievementsProvider::Recomp, 3, 0)))
        })));
        let info = svc.get(&id).await.expect("the unlocks");
        assert_eq!((info.unlocked, info.total), (3, 0));
        assert_eq!(fx.counts(&id), None);
    }

    #[tokio::test]
    async fn reads_them_again_after_a_play_session_of_that_recompilation_only() {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let unlocked = Arc::new(AtomicI64::new(1));
        let read: Arc<RecompReadMock> = {
            let unlocked = unlocked.clone();
            Mock::new(move |_| Ok(Some(recomp_info(unlocked.load(Ordering::SeqCst), 4))))
        };
        let reader = FakeRecomp::new(&read);
        let svc = fx.create(AchievementsOptions::default());
        svc.use_recomp(reader.clone());
        svc.get(&id).await;
        unlocked.store(3, Ordering::SeqCst);
        svc.recomp_played("github:other/recomp").await;
        assert_eq!(read.count(), 1);
        assert!(!reader.was_played(RECOMP));
        svc.recomp_played(RECOMP).await;
        // The reader looks for the unlock file again (it appears with the first unlock).
        assert!(reader.was_played(RECOMP));
        assert_eq!(read.count(), 2);
        assert_eq!(fx.counts(&id), Some((3, 4)));
        // The new answer is the one kept.
        assert_eq!(svc.get(&id).await.map(|info| info.unlocked), Some(3));
        assert_eq!(read.count(), 2);
    }

    #[tokio::test]
    async fn reads_an_installed_recompilation_once_when_it_is_added_recomp_changed_not_again_without_play(
    ) {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let read = read_mock(0, 6);
        let svc = fx.create(AchievementsOptions::default());
        svc.use_recomp(FakeRecomp::new(&read));
        svc.recomp_changed(Some(&strings(&["github:other/recomp"])))
            .await;
        assert_eq!(read.count(), 0);
        svc.recomp_changed(Some(&strings(&[RECOMP]))).await;
        assert_eq!(read.count(), 1);
        assert_eq!(fx.counts(&id), Some((0, 6)));
        // Its counts are on the card now: the start-up pass (every recompilation) leaves it alone.
        svc.recomp_changed(None).await;
        assert_eq!(read.count(), 1);
    }

    #[tokio::test]
    async fn reads_a_recompilation_that_gave_no_list_once_not_again_on_every_start_until_it_changes_or_is_played(
    ) {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let read: Arc<RecompReadMock> = Mock::new(|_| Ok(None));
        let first = fx.create(AchievementsOptions::default());
        first.use_recomp(FakeRecomp::new(&read));
        first.recomp_changed(None).await;
        assert_eq!(read.count(), 1);
        first.dispose();
        // The next start: remembered (in the cache folder), so nothing is read.
        let svc = fx.create(AchievementsOptions::default());
        svc.use_recomp(FakeRecomp::new(&read));
        svc.recomp_changed(None).await;
        assert_eq!(read.count(), 1);
        // It changed (recomp:changed names it): read again.
        svc.recomp_changed(Some(&strings(&[RECOMP]))).await;
        assert_eq!(read.count(), 2);
        // Played, and a list now: counts on the card.
        read.set(|_| Ok(Some(recomp_info(1, 3))));
        svc.recomp_played(RECOMP).await;
        assert_eq!(fx.counts(&id), Some((1, 3)));
    }

    #[tokio::test]
    async fn leaves_the_start_up_read_of_the_recompilations_until_a_running_game_ends() {
        let fx = Fixture::new().await;
        recomp_card(&fx, "xbox360");
        let running = flag(true);
        let read = read_mock(0, 6);
        let svc = fx.create_with(AchievementsOptions::default(), game_running(&running));
        svc.use_recomp(FakeRecomp::new(&read));
        svc.recomp_changed(None).await;
        assert_eq!(read.count(), 0);
        set_flag(&running, false);
        svc.played("steam:620", &iso_now());
        until(|| read.count() == 1).await;
    }

    #[tokio::test]
    async fn leaves_a_recompilation_counts_on_the_card_when_retroachievements_signs_out() {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let svc = fx.create(RaFakes::default().options());
        svc.use_recomp(FakeRecomp::new(&read_mock(1, 2)));
        svc.get(&id).await;
        svc.sync_retro().await;
        assert_eq!(fx.counts(&id), Some((1, 2)));
    }

    #[tokio::test]
    async fn leaves_a_steam_card_with_an_installed_recompilation_to_steams_achievements() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.apply_quietly(
            "steam:620",
            json!({
                "recomp": {
                    "titleKey": "xbox360:portal 2",
                    "count": 1,
                    "installed": [RECOMP],
                    "preferred": RECOMP,
                    "achievements": [RECOMP],
                    "updatedAt": iso_now()
                }
            }),
        );
        fx.set_steam_key();
        let steam_game = game_mock(Some(list_info(4, 51)));
        let read = read_mock(1, 2);
        let svc = fx.create_steam_game(&steam_game);
        svc.use_recomp(FakeRecomp::new(&read));
        assert_eq!(svc.get("steam:620").await, Some(list_info(4, 51)));
        assert_eq!(read.count(), 0);
        svc.recomp_played(RECOMP).await;
        assert_eq!(read.count(), 0);
        assert_eq!(fx.source("steam:620", RECOMP_ACHIEVEMENTS_SOURCE), None);
    }

    #[tokio::test]
    async fn takes_the_counts_off_the_card_once_the_recompilation_is_uninstalled() {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let svc = fx.create(AchievementsOptions::default());
        svc.use_recomp(FakeRecomp::new(&read_mock(2, 4)));
        svc.get(&id).await;
        assert_eq!(fx.counts(&id), Some((2, 4)));
        // Still the recompilation Play starts: nothing to forget.
        svc.forget_stale_recomp();
        assert_eq!(fx.counts(&id), Some((2, 4)));
        uninstall(&fx, &id, false);
        fx.clear_changed();
        svc.forget_stale_recomp();
        assert_eq!(fx.counts(&id), None);
        assert_eq!(fx.source(&id, RECOMP_ACHIEVEMENTS_SOURCE), None);
        assert_eq!(fx.changed(), [vec![id.clone()]]);
    }

    #[tokio::test]
    async fn forgets_stale_counts_when_the_page_opens_before_retroachievements_is_asked() {
        let fx = Fixture::new().await;
        let id = recomp_card(&fx, "xbox360");
        let svc = fx.create(AchievementsOptions::default());
        svc.use_recomp(FakeRecomp::new(&read_mock(2, 4)));
        svc.get(&id).await;
        uninstall(&fx, &id, true);
        assert_eq!(svc.get(&id).await, None);
        assert_eq!(fx.counts(&id), None);
    }
}

// ---------------------------------------------------------------------------
// Steam: games without achievements, and the background scan
// ---------------------------------------------------------------------------

mod steams_no_achievements {
    use super::*;

    fn cod_uo() -> ScannedGame {
        steam_app(2640, "Call of Duty: United Offensive")
    }

    #[tokio::test]
    async fn marks_a_game_steam_lists_no_achievements_for_and_its_page_asks_nothing_more() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod_uo()]);
        fx.clear_changed();
        let steam_game = game_mock(None);
        let steam_count = count_mock(Some(0));
        let svc = fx.create(AchievementsOptions {
            steam_game: as_fn!(steam_game, 2),
            steam_count: as_fn!(steam_count, 1),
            ..Default::default()
        });
        svc.use_steam_account(token());
        assert_eq!(svc.get("steam:2640").await, None);
        assert_eq!(steam_count.calls(), [2640]);
        assert_eq!(
            fx.source("steam:2640", STEAM_ACHIEVEMENTS_SOURCE),
            text(STEAM_ACHIEVEMENTS_NONE)
        );
        assert!(fx.known("steam:2640"));
        assert!(fx.changed().contains(&strings(&["steam:2640"])));
        svc.get("steam:2640").await;
        assert_eq!(steam_game.count(), 1);
        assert_eq!(steam_count.count(), 1);
    }

    #[tokio::test]
    async fn is_not_taken_from_signing_out_a_failed_check_or_a_game_with_achievements() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod_uo()]);
        // Signed out, and Steam's own list could not be read: nothing is known.
        let steam_game = game_mock(None);
        let steam_count: Arc<SteamCountMock> = Mock::new(|_| Err(anyhow::anyhow!("HTTP 503")));
        let svc = fx.create(AchievementsOptions {
            steam_game: as_fn!(steam_game, 2),
            steam_count: as_fn!(steam_count, 1),
            ..Default::default()
        });
        assert_eq!(svc.get("steam:2640").await, None);
        assert!(!fx.known("steam:2640"));
        // Signed out, and Steam lists achievements: the page keeps its sign-in hint.
        steam_count.set(|_| Ok(Some(12)));
        assert_eq!(svc.get("steam:2640").await, None);
        assert_eq!(fx.source("steam:2640", STEAM_ACHIEVEMENTS_SOURCE), None);
        // Signed in, the list came: no check needed.
        steam_game.set(|_| Ok(Some(list_info(1, 12))));
        steam_count.clear();
        svc.use_steam_account(token());
        assert_eq!(svc.get("steam:2640").await, Some(list_info(1, 12)));
        assert_eq!(steam_count.count(), 0);
    }

    #[tokio::test]
    async fn replaces_the_mark_with_counts_once_steam_has_achievements_for_the_game() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod_uo()]);
        fx.apply(
            "steam:2640",
            json!({ "sources": { (STEAM_ACHIEVEMENTS_SOURCE): STEAM_ACHIEVEMENTS_NONE } }),
            ApplyMetadataOptions::default(),
        );
        let steam_progress = progress_mock(&[(2640, 0, 3)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(fx.counts("steam:2640"), Some((0, 3)));
        assert_eq!(fx.source("steam:2640", STEAM_ACHIEVEMENTS_SOURCE), None);
    }
}

mod steam_achievements_scan {
    use super::*;

    #[tokio::test]
    async fn reads_new_games_once_counts_or_steams_none_records_them_and_reads_nothing_again_without_play(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal(), cod()]);
        let steam_progress = progress_mock(&[(620, 3, 51)]);
        let steam_count = count_mock(Some(0));
        let svc = fx.create_steam_count(&steam_progress, &steam_count);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(fx.counts("steam:620").map(|(_, total)| total), Some(51));
        // CoD had no counts: Steam's own list was asked, for it alone.
        assert_eq!(steam_count.calls(), [2640]);
        assert!(fx.known("steam:2640"));
        let record = fx.steam_record();
        let ids: Vec<&String> = record.as_object().expect("an object").keys().collect();
        assert_eq!(sorted(ids), ["steam:2640", "steam:620"]);

        svc.sync_steam().await;
        svc.kick_steam();
        sleep(30).await;
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(steam_count.count(), 1);

        // A game added later is read alone.
        fx.scan_steam(vec![portal(), cod(), tf2()]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
        assert_eq!(steam_progress.calls()[1].0, [440]);
    }

    #[tokio::test]
    async fn reads_a_game_again_once_steams_last_played_or_playtime_moves_past_its_last_read() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![scanned(json!({ "storePlaytimeMinutes": 10 })), tf2()]);
        let steam_progress = progress_mock(&[(620, 1, 51), (440, 1, 520)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
        sleep(5).await;

        // An older last played changes nothing; a newer one (Steam's import) does, for that game only.
        fx.scan_steam(vec![
            scanned(json!({
                "storePlaytimeMinutes": 10,
                "lastPlayed": "2020-01-01T00:00:00.000Z"
            })),
            ScannedGame {
                last_played: Some(iso_now()),
                ..tf2()
            },
        ]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
        assert_eq!(steam_progress.calls()[1].0, [440]);

        // More playtime on Steam: read again.
        fx.scan_steam(vec![scanned(json!({ "storePlaytimeMinutes": 25 })), tf2()]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.calls()[2].0, [620]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 3);
    }

    #[tokio::test]
    async fn keeps_games_waiting_while_nothing_can_read_them_and_reads_them_once_an_account_appears(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal(), tf2()]);
        let steam_progress = progress_mock(&[(620, 2, 51)]);
        let steam_count = count_mock(Some(5));
        let svc = fx.create_steam_count(&steam_progress, &steam_count);
        svc.sync_steam().await;
        svc.use_steam_account(no_token());
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        // Meanwhile Steam's own list (no credential) says once whether each installed game has achievements.
        assert_eq!(sorted(steam_count.calls()), [440, 620]);

        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(fx.unlocked("steam:620"), Some(2));
        // TF2: achievements, but none in this account's progress (another account owns it): read, nothing written, and
        // Steam's own list, which said so already, is not asked again.
        assert_eq!(steam_count.count(), 2);
        assert_eq!(fx.counts("steam:440"), None);
        assert!(!fx.known("steam:440"));
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
    }

    #[tokio::test]
    async fn asks_for_a_hundred_apps_per_request_and_resumes_after_a_restart_from_its_record() {
        let fx = Fixture::new().await;
        fx.scan_steam(
            (0..150)
                .map(|i| steam_app(1000 + i, &format!("Game {i}")))
                .collect(),
        );
        // The second request fails: those games are left for later.
        let steam_progress: Arc<SteamProgressMock> =
            Mock::new(|(ids, _): (Vec<i64>, SteamCredential)| Ok(progress_of_all(&ids, 0, 10)));
        steam_progress.push_once(at_once(|(ids, _): (Vec<i64>, SteamCredential)| {
            Ok(progress_of_all(&ids, 0, 10))
        }));
        steam_progress.push_once(at_once(|_| Err(anyhow::anyhow!("HTTP 502"))));
        let options = || AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_backoff_ms: Some(60 * 60 * 1000),
            ..Default::default()
        };
        let first = fx.create(options());
        first.use_steam_account(token());
        first.sync_steam().await;
        let sizes: Vec<usize> = steam_progress.calls().iter().map(|c| c.0.len()).collect();
        assert_eq!(sizes, [100, 50]);
        first.dispose();
        let record = fx.steam_record();
        let with = |field: &str| {
            record
                .as_object()
                .expect("an object")
                .values()
                .filter(|entry| !entry[field].is_null())
                .count()
        };
        assert_eq!(with("at"), 100);
        assert_eq!(with("retryAt"), 50);

        // A restart: the record holds; the failed games wait out their pause, then only they are read.
        steam_progress.clear();
        let second = fx.create(options());
        second.use_steam_account(token());
        second.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        set_clock_for_tests(Some(date_now() + 2 * 60 * 60 * 1000));
        second.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(steam_progress.calls()[0].0.len(), 50);
        set_clock_for_tests(None);
    }

    #[tokio::test]
    async fn backs_off_after_a_failure_a_rate_limit_and_tries_again_by_itself_once_the_pause_is_over(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = progress_mock(&[(620, 6, 51)]);
        steam_progress.push_once(at_once(|_| {
            Err(http_error(
                "HTTP 429",
                429,
                "https://api.steampowered.com/x",
            ))
        }));
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_backoff_ms: Some(80),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
        // Asked again at once (an import, a kick): the pause holds.
        svc.sync_steam().await;
        svc.kick_steam();
        assert_eq!(steam_progress.count(), 1);
        assert!(fx.warned("rate limited"));
        until(|| fx.unlocked("steam:620") == Some(6)).await;
        assert_eq!(steam_progress.count(), 2);
    }

    #[tokio::test]
    async fn waits_for_the_start_up_delay_before_its_first_pass() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = progress_mock(&[(620, 1, 51)]);
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_start_delay_ms: Some(60),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        svc.kick_steam();
        assert_eq!(steam_progress.count(), 0);
        until(|| steam_progress.count() == 1).await;
        // The counts are written right after the answer.
        until(|| fx.unlocked("steam:620").is_some()).await;
        assert_eq!(fx.unlocked("steam:620"), Some(1));
    }

    #[tokio::test]
    async fn reads_a_game_the_page_already_read_only_after_it_is_played_again() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_game = game_mock(Some(list_info(4, 51)));
        let steam_progress = progress_mock(&[(620, 5, 51)]);
        let svc = fx.create(AchievementsOptions {
            steam_game: as_fn!(steam_game, 2),
            steam_progress: as_fn!(steam_progress, 2),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.get("steam:620").await;
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        sleep(5).await;
        svc.steam_played("steam:620", &iso_now());
        until(|| steam_progress.count() == 1).await;
        until(|| fx.unlocked("steam:620") == Some(5)).await;
    }
}

mod steam_scan_answers_shared_with_paired_pcs {
    use super::*;

    fn tf2_counts(at: i64, unlocked: i64) -> SteamRead {
        SteamRead {
            game_id: "steam:440".to_string(),
            app_id: 440,
            at,
            kind: SteamReadKind::Counts,
            unlocked: Some(unlocked),
            total: Some(12),
        }
    }

    fn none_read(app_id: i64, at: i64) -> SteamRead {
        SteamRead {
            game_id: format!("steam:{app_id}"),
            app_id,
            at,
            kind: SteamReadKind::None,
            unlocked: None,
            total: None,
        }
    }

    #[tokio::test]
    async fn takes_a_paired_pcs_counts_as_its_own_read_and_asks_steam_nothing_for_that_game() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let steam_progress = progress_mock(&[]);
        let svc = fx.create_steam(&steam_progress);
        let before = svc.steam_reads(0).await;
        assert!(before.reads.is_empty());
        let read = tf2_counts(date_now() - 60_000, 3);
        let reads = [read.clone()];
        // Without an account of its own nothing tells the counts are this PC's account's.
        assert_eq!(svc.take_steam_reads(&reads, Some(STEAM_ID)).await, 0);
        svc.use_steam_account(token());
        assert_eq!(svc.take_steam_reads(&reads, Some(STEAM_ID)).await, 1);
        assert_eq!(fx.counts("steam:440"), Some((3, 12)));
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        // And it is this PC's read to pass on: written after the last ask, though read earlier (an hour old here).
        let after = svc.steam_reads(before.up_to).await;
        assert_eq!(after.reads, [read]);
        assert!(svc.steam_reads(after.up_to).await.reads.is_empty());
        svc.dispose();
    }

    #[tokio::test]
    async fn keeps_its_own_newer_read_another_app_id_and_only_takes_no_achievements_from_another_account(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2(), cod()]);
        let steam_progress: Arc<SteamProgressMock> =
            Mock::new(|(ids, _): (Vec<i64>, SteamCredential)| {
                let ids: Vec<i64> = ids.into_iter().filter(|id| *id == 440).collect();
                Ok(progress_of_all(&ids, 5, 12))
            });
        let steam_count = count_mock(Some(0));
        let svc = fx.create_steam_count(&steam_progress, &steam_count);
        svc.use_steam_account(token());
        // Before this PC's own read: another account's counts are not taken, its "none" is.
        let old = date_now() - 3_600_000;
        let taken = svc
            .take_steam_reads(
                &[
                    tf2_counts(old, 9),
                    none_read(2640, old),
                    // Not a game here, and one read by another app id.
                    none_read(1, old),
                ],
                Some("76561190000000001"),
            )
            .await;
        assert_eq!(taken, 1);
        assert!(fx.known("steam:2640"));
        assert_eq!(fx.counts("steam:440"), None);
        svc.sync_steam().await;
        let asked: Vec<Vec<i64>> = steam_progress.calls().into_iter().map(|c| c.0).collect();
        assert_eq!(asked, [vec![440]]);
        assert_eq!(steam_count.count(), 0);
        // This PC's read is newer than the other PC's.
        assert_eq!(
            svc.take_steam_reads(&[tf2_counts(old, 9)], Some(STEAM_ID))
                .await,
            0
        );
        assert_eq!(fx.unlocked("steam:440"), Some(5));
        svc.dispose();
    }

    #[tokio::test]
    async fn reads_a_taken_game_again_once_it_is_played_here_after_that_read() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let steam_progress = progress_mock(&[(440, 6, 12)]);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.take_steam_reads(&[tf2_counts(date_now() - 60_000, 3)], Some(STEAM_ID))
            .await;
        svc.steam_played("steam:440", &iso_now());
        until(|| fx.unlocked("steam:440") == Some(6)).await;
        assert_eq!(steam_progress.count(), 1);
        svc.dispose();
    }

    #[tokio::test]
    async fn names_the_steam_account_it_reads_with_as_the_scan_picks_it() {
        let fx = Fixture::new().await;
        let svc = fx.create(AchievementsOptions::default());
        assert_eq!(svc.steam_identity().await, None);
        // A Settings key alone, or a signed-in account alone.
        fx.set_steam_key();
        assert_eq!(svc.steam_identity().await, text(STEAM_ID));
        // A signed-in account wins over a key for another account (the scan reads with the account).
        svc.use_steam_account(token_for("76561190000000001"));
        assert_eq!(svc.steam_identity().await, text("76561190000000001"));
        // A key for the signed-in account: that account.
        svc.use_steam_account(token());
        assert_eq!(svc.steam_identity().await, text(STEAM_ID));
        svc.dispose();
    }

    #[tokio::test]
    async fn takes_no_counts_when_the_account_changes_while_they_arrive() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let svc = fx.create(AchievementsOptions::default());
        svc.use_steam_account(token());
        // The identity is read, then a sign-out happens before the reads are taken.
        let gate = Arc::new(tokio::sync::Notify::new());
        let account: Arc<AccountMock> = Mock::with(later({
            let gate = gate.clone();
            move |_| {
                let gate = gate.clone();
                async move {
                    gate.notified().await;
                    Ok(Some(token_credential(STEAM_ID, "stored")))
                }
            }
        }));
        svc.use_steam_account(account_fn(&account));
        let taking = tokio::spawn({
            let svc = svc.clone();
            let reads = [tf2_counts(date_now() - 1000, 1)];
            async move { svc.take_steam_reads(&reads, Some(STEAM_ID)).await }
        });
        until(|| account.count() == 1).await;
        svc.steam_signed_out();
        gate.notify_one();
        assert_eq!(taking.await.expect("the reads are handled"), 0);
        assert_eq!(fx.counts("steam:440"), None);
        svc.dispose();
    }

    #[tokio::test]
    async fn does_not_take_its_own_answer_back_from_the_other_pc_its_time_moved_by_the_clock_correction(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let svc = fx.create(AchievementsOptions::default());
        svc.use_steam_account(token());
        let at = date_now() - 60_000;
        assert_eq!(
            svc.take_steam_reads(&[tf2_counts(at, 3)], Some(STEAM_ID))
                .await,
            1
        );
        let sent = svc.steam_reads(0).await;
        // The same answer, a second later: nothing taken, so nothing new to send back.
        assert_eq!(
            svc.take_steam_reads(&[tf2_counts(at + 1200, 3)], Some(STEAM_ID))
                .await,
            0
        );
        assert!(svc.steam_reads(sent.up_to).await.reads.is_empty());
        // A new answer at about that time is news.
        assert_eq!(
            svc.take_steam_reads(&[tf2_counts(at + 1200, 4)], Some(STEAM_ID))
                .await,
            1
        );
        assert_eq!(fx.unlocked("steam:440"), Some(4));
        svc.dispose();
    }

    #[tokio::test]
    async fn stamps_on_from_the_newest_saved_read_after_a_restart_with_the_clock_set_back() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let ahead = date_now() + 3_600_000;
        fx.write_cache(
            "steam-scans.json",
            &json!({
                "steam:440": {
                    "at": date_now() - 1000,
                    "appId": 440,
                    "none": true,
                    "changedAt": ahead
                }
            }),
        );
        let svc = fx.create(AchievementsOptions::default());
        assert!(svc.steam_reads(0).await.up_to >= ahead);
        svc.dispose();
    }
}

mod steam_scan_what_it_reads_again_and_when {
    use super::*;

    /// Counts for every app asked about but CoD UO.
    fn counts_of(unlocked: i64) -> Arc<SteamProgressMock> {
        Mock::new(move |(ids, _): (Vec<i64>, SteamCredential)| {
            let ids: Vec<i64> = ids.into_iter().filter(|id| *id != 2640).collect();
            Ok(progress_of_all(&ids, unlocked, 51))
        })
    }

    fn refusing() -> Arc<SteamProgressMock> {
        Mock::new(|_| Err(steam_auth_error()))
    }

    #[tokio::test]
    async fn keeps_no_mark_when_the_store_cannot_say_and_reads_that_game_again_only_once_played() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod()]);
        let steam_count = count_mock(None);
        let svc = fx.create_steam_count(&progress_mock(&[]), &steam_count);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert!(!fx.known("steam:2640"));
        assert!(fx.steam_record()["steam:2640"]["at"].is_number());
        svc.sync_steam().await;
        assert_eq!(steam_count.count(), 1);
    }

    #[tokio::test]
    async fn puts_the_none_mark_back_after_a_new_metadata_match_dropped_it_without_asking_steam() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod()]);
        let steam_progress = progress_mock(&[]);
        let steam_count = count_mock(Some(0));
        let steam_game = game_mock(None);
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            steam_game: as_fn!(steam_game, 2),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert!(fx.known("steam:2640"));
        // The page opens after the match: the stat stays hidden.
        fx.rematch("steam:2640", "2640");
        assert!(!fx.known("steam:2640"));
        assert_eq!(svc.get("steam:2640").await, None);
        assert!(fx.known("steam:2640"));
        // Or the scan's next pass puts it back.
        fx.rematch("steam:2640", "2640");
        svc.sync_steam().await;
        assert!(fx.known("steam:2640"));
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(steam_count.count(), 1);
        assert_eq!(steam_game.count(), 0);
    }

    #[tokio::test]
    async fn reads_a_game_played_here_once_not_again_when_steam_catches_up_with_that_session() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![scanned(json!({ "storePlaytimeMinutes": 10 }))]);
        let steam_progress = counts_of(1);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        sleep(5).await;
        let session = fx.library.begin_session("steam:620");
        sleep(5).await;
        fx.library.end_session(&session, Some(30));
        svc.steam_played("steam:620", &iso_now());
        until(|| steam_progress.count() == 2).await;
        sleep(20).await;
        // Steam's import: the same session's playtime and Steam's own last played (its launch, just after).
        let started = chrono::DateTime::parse_from_rfc3339(&session.started_at)
            .expect("a date")
            .timestamp_millis();
        fx.scan_steam(vec![scanned(json!({
            "storePlaytimeMinutes": 40,
            "lastPlayed": iso(started + 1)
        }))]);
        svc.sync_steam().await;
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
        // A later play through Steam itself is new.
        fx.scan_steam(vec![scanned(json!({
            "storePlaytimeMinutes": 70,
            "lastPlayed": iso(date_now() + 1000)
        }))]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 3);
    }

    #[tokio::test]
    async fn reads_a_game_again_once_a_session_played_on_a_paired_pc_arrives() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = counts_of(1);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        sleep(5).await;
        // Played there before this PC read it, but it only arrives now.
        fx.library.add_synced_sessions(
            &[SyncedSession {
                id: "remote-1".to_string(),
                game_id: "steam:620".to_string(),
                started_at: iso(date_now() - 60 * 60 * 1000),
                ended_at: iso(date_now() - 60 * 1000),
                minutes: 59,
                store: None,
            }],
            "pc-2",
        );
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
    }

    #[tokio::test]
    async fn reads_a_last_played_ahead_of_this_clock_once_not_on_every_pass() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = counts_of(1);
        let svc = fx.create_steam(&steam_progress);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let ahead = iso(date_now() + 24 * 60 * 60 * 1000);
        fx.scan_steam(vec![scanned(json!({ "lastPlayed": ahead }))]);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 2);
        svc.sync_steam().await;
        svc.kick_steam();
        sleep(30).await;
        assert_eq!(steam_progress.count(), 2);
    }

    #[tokio::test]
    async fn stops_on_a_refused_credential_without_holding_the_games_back_until_an_import_or_sign_in(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_progress = refusing();
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_backoff_ms: Some(5),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let tries = steam_progress.count();
        assert!(tries > 0);
        assert!(fx.steam_record()["steam:620"]["retryAt"].is_null());
        // Library changes do not ask again, nor does any timer.
        svc.kick_steam();
        sleep(60).await;
        assert_eq!(steam_progress.count(), tries);
        // The owned import after a sign-in does.
        steam_progress.set(|_| Ok(progress(&[(620, 2, 51)])));
        svc.sync_steam().await;
        assert_eq!(fx.unlocked("steam:620"), Some(2));
    }

    #[tokio::test]
    async fn checks_the_installed_games_once_with_steams_own_list_while_steam_refuses_every_credential(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod(), tf2()]);
        // An owned game that is not installed is left to a credential.
        let owned: OwnedGame =
            serde_json::from_value(json!({ "externalId": "47810", "title": "Owned only" }))
                .expect("an owned game");
        fx.library.merge_owned(StoreSourceId::Steam, &[owned], None);
        let steam_progress = refusing();
        let steam_count: Arc<SteamCountMock> =
            Mock::new(|app_id| Ok(Some(if app_id == 2640 { 0 } else { 12 })));
        let svc = fx.create_steam_count(&steam_progress, &steam_count);
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(sorted(steam_count.calls()), [440, 2640]);
        assert!(fx.known("steam:2640"));
        assert!(!fx.known("steam:440"));
        let record = fx.steam_record();
        assert_eq!(record["steam:2640"]["none"], true);
        assert!(record["steam:440"]["at"].is_null());

        // Once each: library changes and passes do not ask again.
        svc.kick_steam();
        sleep(40).await;
        svc.sync_steam().await;
        assert_eq!(steam_count.count(), 2);

        // A game installed later is checked alone.
        steam_count.set(|_| Ok(Some(0)));
        fx.scan_steam(vec![cod(), tf2(), steam_app(1238040, "Dragon Age II")]);
        svc.kick_steam();
        until(|| steam_count.count() == 3).await;
        assert_eq!(steam_count.calls()[2], 1238040);
        until(|| fx.known("steam:1238040")).await;

        // A credential Steam accepts reads the counts of the game the list said has some.
        steam_progress.set(|(ids, _)| Ok(progress_of_all(&ids, 4, 12)));
        svc.sync_steam().await;
        assert_eq!(fx.counts("steam:440"), Some((4, 12)));
        svc.dispose();
    }

    #[tokio::test]
    async fn forgets_the_old_apps_answer_when_the_keyless_check_reads_a_game_matched_to_another_app(
    ) {
        let fx = Fixture::new().await;
        let as_app = |app_id: i64| {
            scanned(json!({
                "externalId": "777",
                "title": "Rematched",
                "extra": { "steamAppId": app_id }
            }))
        };
        fx.scan_steam(vec![as_app(2640)]);
        let steam_progress = progress_mock(&[]);
        let steam_count: Arc<SteamCountMock> =
            Mock::new(|app_id| Ok(Some(if app_id == 2640 { 0 } else { 12 })));
        let steam_game = game_mock(None);
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            steam_game: as_fn!(steam_game, 2),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert!(fx.known("steam:777"));

        // Matched to an app with achievements, while Steam refuses the credential.
        fx.scan_steam(vec![as_app(440)]);
        fx.rematch("steam:777", "440");
        steam_progress.set(|_| Err(steam_auth_error()));
        svc.sync_steam().await;
        assert_eq!(steam_count.calls(), [2640, 440]);
        let entry = fx.steam_record()["steam:777"].clone();
        assert_eq!(entry["appId"], 440);
        assert!(entry["none"].is_null());
        assert!(entry["at"].is_null());
        // Opening its page does not put the old app's "none" back.
        svc.get("steam:777").await;
        assert!(!fx.known("steam:777"));
        svc.dispose();
    }

    #[tokio::test]
    async fn checks_the_installed_games_with_steams_own_list_while_there_is_no_steam_credential_at_all(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod()]);
        let steam_progress = progress_mock(&[]);
        let steam_count = count_mock(Some(0));
        let svc = fx.create_steam_count(&steam_progress, &steam_count);
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        assert_eq!(steam_count.calls(), [2640]);
        assert!(fx.known("steam:2640"));
        svc.sync_steam().await;
        assert_eq!(steam_count.count(), 1);
        svc.dispose();
    }

    #[tokio::test]
    async fn doubles_the_pause_while_steams_own_list_keeps_refusing_and_asks_only_that_list_again()
    {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod()]);
        let steam_progress = progress_mock(&[]);
        let times: Arc<Mutex<Vec<i64>>> = Arc::default();
        let steam_count: Arc<SteamCountMock> = {
            let times = times.clone();
            Mock::new(move |_| {
                times.lock().push(date_now());
                Err(http_error(
                    "HTTP 429",
                    429,
                    "https://api.steampowered.com/x",
                ))
            })
        };
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            steam_backoff_ms: Some(40),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        until(|| times.lock().len() == 3).await;
        let times = times.lock().clone();
        assert!(times[2] - times[1] >= 75, "{times:?}");
        assert_eq!(steam_progress.count(), 1);
        svc.dispose();
    }

    #[tokio::test]
    async fn waits_as_long_as_steam_asked_in_its_retry_after() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![cod()]);
        let times: Arc<Mutex<Vec<i64>>> = Arc::default();
        let steam_count: Arc<SteamCountMock> = {
            let times = times.clone();
            Mock::new(move |_| {
                let mut times = times.lock();
                times.push(date_now());
                if times.len() == 1 {
                    return Err(http_error_after(
                        "HTTP 429",
                        429,
                        "https://api.steampowered.com/x",
                        Some(150),
                    ));
                }
                Ok(Some(0))
            })
        };
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(progress_mock(&[]), 2),
            steam_count: as_fn!(steam_count, 1),
            steam_backoff_ms: Some(10),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        until(|| fx.known("steam:2640")).await;
        let times = times.lock().clone();
        assert!(times[1] - times[0] >= 140, "{times:?}");
    }

    #[tokio::test]
    async fn stops_retrying_a_game_that_keeps_failing_until_it_is_played_imported_or_signed_in_again(
    ) {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![tf2()]);
        let steam_count: Arc<SteamCountMock> =
            Mock::new(|_| Err(anyhow::anyhow!("Steam sent no achievement list for 440")));
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(progress_mock(&[]), 2),
            steam_count: as_fn!(steam_count, 1),
            steam_backoff_ms: Some(5),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        until(|| steam_count.count() == 5).await;
        sleep(120).await;
        assert_eq!(steam_count.count(), 5);
        let entry = fx.steam_record()["steam:440"].clone();
        assert!(entry["parkedAt"].is_number());
        assert!(entry["retryAt"].is_null());
        steam_count.set(|_| Ok(Some(12)));
        svc.sync_steam().await;
        assert_eq!(steam_count.count(), 6);
        assert!(fx.steam_record()["steam:440"]["at"].is_number());
    }

    #[tokio::test]
    async fn keeps_a_sooner_kick_when_a_pass_ends_with_a_failed_games_later_retry() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal(), tf2()]);
        let steam_count: Arc<SteamCountMock> = Mock::new(|_| Err(anyhow::anyhow!("HTTP 500")));
        let steam_progress: Arc<SteamProgressMock> =
            Mock::new(|(ids, _): (Vec<i64>, SteamCredential)| {
                let ids: Vec<i64> = ids.into_iter().filter(|id| *id == 620).collect();
                Ok(progress_of_all(&ids, 1, 51))
            });
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            steam_backoff_ms: Some(60 * 60 * 1000),
            steam_kick_delay_ms: Some(80),
            ..Default::default()
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let retry_at = fx.steam_record()["steam:440"]["retryAt"]
            .as_i64()
            .expect("a retry");
        assert!(retry_at > date_now() + 30 * 60 * 1000);
        // A new game's pass: Portal 2's session ends meanwhile, and its kick is due long before TF2's retry.
        fx.scan_steam(vec![portal(), tf2(), steam_app(400, "Portal")]);
        steam_progress.push_once(later({
            let svc = svc.clone();
            move |_| {
                let svc = svc.clone();
                async move {
                    svc.steam_played("steam:620", &iso(date_now() + 1));
                    sleep(20).await;
                    Ok(progress(&[(400, 0, 15)]))
                }
            }
        }));
        svc.sync_steam().await;
        until(|| steam_progress.calls().iter().any(|c| c.0 == [620])).await;
    }

    #[tokio::test]
    async fn writes_the_marks_of_a_long_pass_in_batches() {
        let fx = Fixture::new().await;
        fx.scan_steam(
            (0..30)
                .map(|i| steam_app(5000 + i, &format!("Old {i}")))
                .collect(),
        );
        fx.clear_changed();
        let svc = fx.create_steam_count(&progress_mock(&[]), &count_mock(Some(0)));
        svc.use_steam_account(token());
        svc.sync_steam().await;
        let changed = fx.changed();
        assert_eq!(changed.iter().flatten().count(), 30);
        assert!(changed.len() <= 2);
    }

    #[tokio::test]
    async fn reads_nothing_while_a_game_runs_and_goes_on_once_it_ends() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        fx.scan(SourceId::Epic, vec![epic_no_appid()]);
        let running = flag(true);
        let steam_progress = counts_of(1);
        let svc = fx.create_with(
            AchievementsOptions {
                steam_progress: as_fn!(steam_progress, 2),
                ..Default::default()
            },
            game_running(&running),
        );
        svc.use_steam_account(token());
        svc.sync_steam().await;
        svc.kick_steam();
        sleep(30).await;
        assert_eq!(steam_progress.count(), 0);
        set_flag(&running, false);
        // Another store's game ended: the held pass goes on.
        let epic = fx
            .library
            .games()
            .into_iter()
            .find(|g| g.source == SourceId::Epic)
            .expect("the Epic game");
        svc.steam_played(&epic.id, &iso_now());
        until(|| steam_progress.count() == 1).await;
    }

    #[tokio::test]
    async fn asks_steams_own_list_once_per_page_while_signed_out_again_only_after_a_play() {
        let fx = Fixture::new().await;
        fx.scan_steam(vec![portal()]);
        let steam_count = count_mock(Some(51));
        let svc = fx.create(AchievementsOptions {
            steam_game: as_fn!(game_mock(None), 2),
            steam_count: as_fn!(steam_count, 1),
            ..Default::default()
        });
        svc.get("steam:620").await;
        svc.get("steam:620").await;
        assert_eq!(steam_count.count(), 1);
        svc.steam_played("steam:620", &iso_now());
        svc.get("steam:620").await;
        assert_eq!(steam_count.count(), 2);
        // Not recorded as read: once an account appears, the scan still reads the game's counts.
        sleep(20).await;
        svc.dispose();
        let signed_in = fx.create_steam(&counts_of(7));
        signed_in.use_steam_account(token());
        signed_in.sync_steam().await;
        assert_eq!(fx.unlocked("steam:620"), Some(7));
    }
}

// ---------------------------------------------------------------------------
// The RetroAchievements scan
// ---------------------------------------------------------------------------

mod retroachievements_scan {
    use super::*;

    #[tokio::test]
    async fn matches_and_reads_new_roms_once_and_a_rom_again_only_after_it_is_played() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let ra_recent = recent_none();
        let svc = fx.create(AchievementsOptions {
            ra_kick_delay_ms: Some(5),
            ..fakes.with_recent(&ra_recent)
        });
        let ids = fx.add_roms();
        svc.kick_retro(Some(0));
        until(|| fx.counts(&ids.chrono).is_some()).await;
        until(|| fx.any_status(|s| s.state == RetroAchievementsStatusState::SignedIn)).await;
        // A few new matches: one request each (no completion request for the whole account).
        assert_eq!(fakes.ra_completion.count(), 0);
        assert_eq!(fx.counts(&ids.chrono), Some((21, 77)));
        assert_eq!(fx.ra_source(&ids.chrono), text("319"));
        assert_eq!(ra_recent.count(), 1);
        let reads = fakes.ra_game.count();
        // Nothing new, nothing played: a pass asks nothing (not even the account again).
        svc.kick_retro(Some(0));
        sleep(30).await;
        assert_eq!(fakes.ra_game.count(), reads);
        assert_eq!(fakes.ra_profile.count(), 1);
        assert_eq!(ra_recent.count(), 1);
        // Played: that ROM only is read again.
        svc.played(&ids.chrono, &iso(date_now() + 1000));
        until(|| fakes.ra_game.count() == reads + 1).await;
        assert_eq!(fakes.ra_game.calls().last().map(|c| c.0), Some(319));
        let record = fx.ra_record();
        assert_eq!(record[ids.chrono.as_str()]["raId"], 319);
        assert_eq!(record[ids.chrono.as_str()]["account"], "jeremy");
        // The key never goes into the record.
        assert!(!record.to_string().contains("ra-key"));
    }

    #[tokio::test]
    async fn refreshes_roms_played_on_other_devices_from_retroachievements_recently_played_list_once_per_start(
    ) {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let ids = fx.add_roms();
        let first = fx.create(RaFakes::default().with_recent(&recent_none()));
        first.kick_retro(Some(0));
        until(|| fx.counts(&ids.chrono).is_some()).await;
        sleep(20).await;
        first.dispose();
        let fakes = RaFakes::default();
        let ra_recent: Arc<RaRecentMock> = Mock::new(|_| {
            Ok(vec![RaRecentGame {
                game_id: 319,
                unlocked: 50,
                unlocked_hardcore: 40,
                total: 77,
                last_played: Some(iso(date_now() + 60_000)),
            }])
        });
        let svc = fx.create(fakes.with_recent(&ra_recent));
        svc.kick_retro(Some(0));
        until(|| fx.unlocked(&ids.chrono) == Some(50)).await;
        // Nothing was due: no game was asked about one by one.
        assert_eq!(fakes.ra_game.count(), 0);
        assert_eq!(ra_recent.count(), 1);
    }

    #[tokio::test]
    async fn waits_after_a_failure_and_tries_the_due_roms_again_by_itself() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fail = flag(true);
        let fakes = RaFakes {
            ra_game: Mock::new({
                let fail = fail.clone();
                move |_| {
                    // No network: the whole scan waits.
                    if is_set(&fail) {
                        return Err(http_error("offline", 0, "https://ra"));
                    }
                    Ok(Some(ra_info(5, 77)))
                }
            }),
            ..Default::default()
        };
        let svc = fx.create(AchievementsOptions {
            ra_backoff_ms: Some(20),
            ..fakes.with_recent(&recent_none())
        });
        let ids = fx.add_roms();
        svc.kick_retro(Some(0));
        until(|| {
            fx.any_status(|s| {
                s.state == RetroAchievementsStatusState::SignedIn
                    && s.message.as_ref().is_some_and(|m| !m.is_empty())
            })
        })
        .await;
        assert_eq!(fx.counts(&ids.chrono), None);
        set_flag(&fail, false);
        until(|| fx.unlocked(&ids.chrono) == Some(5)).await;
    }

    #[tokio::test]
    async fn keeps_the_other_roms_answers_when_one_games_read_fails_and_asks_that_one_again_later()
    {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fail = flag(true);
        let fakes = RaFakes {
            ra_game: Mock::new({
                let fail = fail.clone();
                move |(id, _)| {
                    if id == 228 && is_set(&fail) {
                        return Err(http_error("HTTP 500", 500, "https://ra"));
                    }
                    Ok(Some(if id == 319 {
                        ra_info(21, 77)
                    } else {
                        ra_info(3, 96)
                    }))
                }
            }),
            ra_completion: Mock::new(|_| Ok(Vec::new())),
            ..Default::default()
        };
        // A failed recently played list keeps what the pass found too.
        let ra_recent: Arc<RaRecentMock> =
            Mock::new(|_| Err(http_error("HTTP 502", 502, "https://ra")));
        let ids = fx.add_roms();
        let svc = fx.create(AchievementsOptions {
            ra_backoff_ms: Some(20),
            ..fakes.with_recent(&ra_recent)
        });
        svc.kick_retro(Some(0));
        until(|| fx.unlocked(&ids.chrono) == Some(21)).await;
        assert_eq!(fx.counts(&ids.smw), None);
        // The record is written right after the counts.
        let entry = || {
            read_json(&fx.cache_file("ra-scans.json"))
                .map(|record| record[ids.smw.as_str()].clone())
                .filter(|entry| !entry.is_null())
        };
        let seen: Mutex<Option<Value>> = Mutex::new(None);
        until(|| {
            *seen.lock() = entry();
            seen.lock().is_some()
        })
        .await;
        let seen = seen.into_inner().expect("the entry");
        assert_eq!(seen["fails"], 1);
        assert!(seen["at"].is_null());
        set_flag(&fail, false);
        until(|| fx.unlocked(&ids.smw) == Some(3)).await;
    }

    #[tokio::test]
    async fn matches_a_rom_again_when_its_console_list_could_not_be_downloaded_instead_of_counting_it_as_read(
    ) {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let list_fails = flag(true);
        let fakes = RaFakes {
            ra_game_list: Mock::new({
                let list_fails = list_fails.clone();
                move |_| {
                    if is_set(&list_fails) {
                        return Err(http_error("HTTP 500", 500, "https://ra"));
                    }
                    Ok(snes_games())
                }
            }),
            ..Default::default()
        };
        let ids = fx.add_roms();
        let svc = fx.create(AchievementsOptions {
            ra_backoff_ms: Some(20),
            ..fakes.with_recent(&recent_none())
        });
        svc.kick_retro(Some(0));
        until(|| fakes.ra_game_list.count() >= 1).await;
        sleep(10).await;
        assert_eq!(fx.counts(&ids.chrono), None);
        // Not marked as read: once the list comes, the ROMs are matched by themselves.
        set_flag(&list_fails, false);
        until(|| fx.unlocked(&ids.chrono) == Some(21)).await;
    }

    #[tokio::test]
    async fn hashes_nothing_while_a_game_runs_and_goes_on_once_it_ends() {
        let fx = Fixture::new().await;
        let running = flag(false);
        let fakes = RaFakes {
            hash_rom: Mock::new({
                let running = running.clone();
                move |(path, _): (PathBuf, u32)| {
                    // A game starts while the first ROM is hashed.
                    set_flag(&running, true);
                    Ok(rom_hash_of(&path))
                }
            }),
            ..Default::default()
        };
        let ids = fx.add_roms();
        let svc = fx.create_with(fakes.options(), game_running(&running));
        svc.kick_retro(Some(0));
        until(|| fakes.hash_rom.count() == 1).await;
        sleep(40).await;
        assert_eq!(fakes.hash_rom.count(), 1);
        set_flag(&running, false);
        fakes.hash_rom.set(|(path, _)| Ok(rom_hash_of(&path)));
        svc.played("steam:620", &iso_now());
        until(|| fakes.hash_rom.count() == 5).await;
        assert!(svc.ra_hash_of(&fx.game(&ids.smw)).is_some());
    }

    #[tokio::test]
    async fn hashes_nothing_for_the_clients_while_this_pc_does_not_host() {
        let fx = Fixture::new().await;
        let fakes = RaFakes::default();
        fx.add_roms();
        let svc = fx.create_with(
            fakes.options(),
            ExtraDeps {
                game_running: None,
                hash_for_clients: Some(Arc::new(|| false)),
            },
        );
        svc.kick_retro(Some(0));
        sleep(60).await;
        assert_eq!(fakes.hash_rom.count(), 0);
        assert_eq!(
            svc.retro_status().state,
            RetroAchievementsStatusState::SignedOut
        );
    }

    #[tokio::test]
    async fn hashes_the_roms_without_an_account_for_the_paired_clients() {
        let fx = Fixture::new().await;
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.options());
        let ids = fx.add_roms();
        let smw = fx.game(&ids.smw);
        assert_eq!(svc.ra_hash_of(&smw), None);
        svc.kick_retro(Some(0));
        until(|| svc.ra_hash_of(&smw).as_deref() == Some("aaa111")).await;
        assert_eq!(
            svc.retro_status().state,
            RetroAchievementsStatusState::SignedOut
        );
        assert_eq!(fakes.ra_game_list.count(), 0);
    }
}

mod a_paired_hosts_roms {
    use super::*;

    const HOST_SMW: &str = "remote:host-1:rom:snes:smw";
    const HOST_UNKNOWN: &str = "remote:host-1:rom:snes:odd";

    fn host_rom(id: &str, title: &str, file: &str, ra_hash: Option<&str>) -> Game {
        let host_game_id = id.splitn(3, ':').nth(2).expect("a host game id");
        let mut remote = json!({
            "hostId": "host-1",
            "hostName": "Den PC",
            "hostGameId": host_game_id,
            "streamable": true,
            "downloadable": true
        });
        if let Some(ra_hash) = ra_hash {
            remote["raHash"] = json!(ra_hash);
        }
        serde_json::from_value(json!({
            "id": id,
            "source": "rom",
            "externalId": format!("snes/{file}"),
            "platformId": "snes",
            "title": title,
            "sortTitle": title.to_lowercase(),
            "installed": false,
            "launch": { "kind": "uri", "uri": "" },
            "tracking": { "mode": "none" },
            "hidden": false,
            "favorite": false,
            "playtimeMinutes": 0,
            "playCount": 0,
            "addedAt": iso_now(),
            "metadata": {},
            "media": {},
            "metadataStatus": "done",
            "user": {},
            "remote": remote
        }))
        .expect("a valid game")
    }

    fn smw_cart() -> Game {
        host_rom(HOST_SMW, "Some Cart", "cart.sfc", Some("aaa111"))
    }

    /// `useRemote({ games, pairedHosts, changed })`; `hosts` None: a source without `pairedHosts`.
    struct FakeRemote {
        games: Mutex<Vec<Game>>,
        hosts: Mutex<Option<i64>>,
        changed: AtomicUsize,
    }

    impl FakeRemote {
        fn new(games: Vec<Game>, hosts: Option<i64>) -> Arc<Self> {
            Arc::new(FakeRemote {
                games: Mutex::new(games),
                hosts: Mutex::new(hosts),
                changed: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl RemoteGamesSource for FakeRemote {
        async fn games(&self) -> anyhow::Result<Vec<Game>> {
            Ok(self.games.lock().clone())
        }

        async fn paired_hosts(&self) -> Option<anyhow::Result<i64>> {
            self.hosts.lock().map(Ok)
        }

        fn changed(&self) {
            self.changed.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn list_of(read: RemoteRomRead) -> AchievementsInfo {
        match read {
            RemoteRomRead::List { info } => info,
            other => panic!("not a list: {other:?}"),
        }
    }

    /// `remoteRetro(id)` as `(raId, unlocked, total)`.
    fn remote_counts(svc: &AchievementsService, id: &str) -> Option<(i64, i64, i64)> {
        match svc.remote_retro(id)? {
            RemoteRetroCounts::Counts {
                ra_id,
                unlocked,
                total,
                ..
            } => Some((ra_id, unlocked, total)),
            RemoteRetroCounts::None { .. } => None,
        }
    }

    #[tokio::test]
    async fn matches_them_with_this_pcs_account_by_the_hosts_hash_keeps_their_counts_and_answers_their_page(
    ) {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.with_recent(&recent_none()));
        let remote = FakeRemote::new(
            vec![
                smw_cart(),
                host_rom(HOST_UNKNOWN, "Zzz Unknown", "zzz.sfc", Some("ffff00")),
            ],
            None,
        );
        svc.use_remote(remote.clone());
        svc.kick_retro(Some(0));
        until(|| svc.remote_retro(HOST_SMW).is_some()).await;
        assert_eq!(remote_counts(&svc, HOST_SMW), Some((228, 0, 96)));
        // Hashed as RetroAchievements does, in a whole list, no title: no achievements.
        assert_eq!(
            svc.remote_retro(HOST_UNKNOWN),
            Some(RemoteRetroCounts::None { none: true })
        );
        until(|| remote.changed.load(Ordering::SeqCst) > 0).await;
        // Its page: this PC's list of the matched game.
        let read = svc.get_remote(HOST_SMW).await.expect("the list");
        assert_eq!(
            list_of(read).provider,
            Some(AchievementsProvider::Retroachievements)
        );
        assert_eq!(fakes.ra_game.calls().last().map(|c| c.0), Some(228));
        // This account found none: no list, and not the host's either (the card shows none).
        assert_eq!(
            svc.get_remote(HOST_UNKNOWN).await.expect("read"),
            RemoteRomRead::None
        );
        // Signed out: nothing of this account's shows, and the page asks the host.
        fx.set_ra("", "");
        assert_eq!(svc.remote_retro(HOST_SMW), None);
        assert_eq!(
            svc.get_remote(HOST_SMW).await.expect("read"),
            RemoteRomRead::Host
        );
    }

    #[tokio::test]
    async fn matches_a_rom_from_a_host_that_sends_no_hash_by_its_title() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let svc = fx.create(RaFakes::default().with_recent(&recent_none()));
        svc.use_remote(FakeRemote::new(
            vec![host_rom(
                HOST_SMW,
                "Chrono Trigger (USA)",
                "Chrono Trigger (USA).sfc",
                None,
            )],
            None,
        ));
        let read = svc.get_remote(HOST_SMW).await.expect("the list");
        assert_eq!(list_of(read).unlocked, 21);
        assert_eq!(remote_counts(&svc, HOST_SMW), Some((319, 21, 77)));
    }

    #[tokio::test]
    async fn fails_a_page_read_with_this_pcs_counts_on_the_card_instead_of_showing_the_hosts_list()
    {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let fakes = RaFakes::default();
        let svc = fx.create(fakes.with_recent(&recent_none()));
        svc.use_remote(FakeRemote::new(vec![smw_cart()], None));
        svc.kick_retro(Some(0));
        until(|| svc.remote_retro(HOST_SMW).is_some()).await;
        fakes
            .ra_game
            .set(|_| Err(http_error("HTTP 500", 500, "https://ra")));
        let err = svc.get_remote(HOST_SMW).await.expect_err("the read fails");
        assert!(err.downcast_ref::<HttpError>().is_some());
    }

    #[tokio::test]
    async fn drops_the_host_roms_from_the_record_once_no_host_is_paired() {
        let fx = Fixture::new().await;
        fx.set_ra_creds();
        let svc = fx.create(RaFakes::default().with_recent(&recent_none()));
        let remote = FakeRemote::new(vec![smw_cart()], Some(1));
        svc.use_remote(remote.clone());
        svc.kick_retro(Some(0));
        until(|| svc.remote_retro(HOST_SMW).is_some()).await;
        // Offers not loaded yet (a host is still paired): the entry stays.
        remote.games.lock().clear();
        svc.sync_retro().await;
        assert!(!fx.ra_record()[HOST_SMW].is_null());
        *remote.hosts.lock() = Some(0);
        svc.sync_retro().await;
        assert!(fx.ra_record()[HOST_SMW].is_null());
    }
}

// ---------------------------------------------------------------------------
// GOG and Epic
// ---------------------------------------------------------------------------

fn store_list(provider: AchievementsProvider, unlocked: i64, total: i64) -> StoreRead {
    StoreRead::List {
        info: provided(provider, unlocked, total),
    }
}

/// `vi.fn(async () => (signedIn ? list(1, 3) : { kind: 'signed-out' }))`.
fn signed_in_read(signed_in: &Arc<AtomicBool>, list: StoreRead) -> Arc<StoreReadMock> {
    let signed_in = signed_in.clone();
    Mock::new(move |_| {
        Ok(if is_set(&signed_in) {
            list.clone()
        } else {
            StoreRead::SignedOut
        })
    })
}

fn known_without_store(fx: &Fixture, id: &str) -> bool {
    known_without_store_achievements(&fx.game(id))
}

mod gog_achievements {
    use super::*;

    const GOG_ID: &str = "1454587428";

    fn add_gog_with(fx: &Fixture, extra: Value) -> String {
        fx.scan_one(
            SourceId::Gog,
            scanned(json!({
                "source": "gog",
                "externalId": GOG_ID,
                "platformId": "gog",
                "title": "Fallout: New Vegas",
                "launch": { "kind": "uri", "uri": format!("goggalaxy://openGameView/{GOG_ID}") },
                "extra": extra
            })),
        )
    }

    fn add_gog(fx: &Fixture) -> String {
        add_gog_with(fx, json!({ "gogProductId": GOG_ID }))
    }

    fn gog_list(unlocked: i64, total: i64) -> StoreRead {
        store_list(AchievementsProvider::Gog, unlocked, total)
    }

    fn gog_options(read: &Arc<StoreReadMock>) -> AchievementsOptions {
        AchievementsOptions {
            gog_read: as_fn!(read, 2),
            store_start_delay_ms: Some(0),
            store_scan_gap_ms: Some(0),
            ..Default::default()
        }
    }

    fn gog_service(fx: &Fixture, read: &Arc<StoreReadMock>) -> AchievementsService {
        fx.create(gog_options(read))
    }

    #[tokio::test]
    async fn reads_a_gog_game_once_when_it_joins_the_library_then_only_after_it_is_played() {
        let fx = Fixture::new().await;
        let id = add_gog(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(gog_list(4, 10)));
        let svc = gog_service(&fx, &read);
        svc.sync_store("gog").await;
        assert!(read
            .calls()
            .contains(&(GOG_ID.to_string(), StoreReadPriority::Scan)));
        assert_eq!(fx.counts(&id), Some((4, 10)));
        assert_eq!(fx.source(&id, GOG_ACHIEVEMENTS_SOURCE), text(GOG_ID));
        svc.sync_store("gog").await;
        assert_eq!(read.count(), 1);
        read.set(|_| Ok(gog_list(6, 10)));
        svc.played(&id, &iso(date_now() + 1000));
        until(|| fx.unlocked(&id) == Some(6)).await;
        assert_eq!(read.count(), 2);
    }

    #[tokio::test]
    async fn waits_while_gog_is_signed_out_and_reads_once_signed_in() {
        let fx = Fixture::new().await;
        let id = add_gog(&fx);
        let signed_in = flag(false);
        let read = signed_in_read(&signed_in, gog_list(1, 3));
        let svc = gog_service(&fx, &read);
        svc.sync_store("gog").await;
        assert_eq!(fx.counts(&id), None);
        // Still waiting: a library change asks nothing.
        svc.kick();
        sleep(30).await;
        assert_eq!(read.count(), 1);
        set_flag(&signed_in, true);
        svc.sync_store("gog").await;
        assert_eq!(fx.counts(&id), Some((1, 3)));
    }

    #[tokio::test]
    async fn marks_a_game_gog_has_no_achievements_for_keeps_the_mark_on_sign_out_and_drops_the_counts(
    ) {
        let fx = Fixture::new().await;
        let id = add_gog(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(StoreRead::None));
        let svc = gog_service(&fx, &read);
        svc.sync_store("gog").await;
        assert!(known_without_store(&fx, &id));
        assert_eq!(fx.counts(&id), None);
        // Counts from a later read replace the mark; a sign-out takes the counts, not a "none".
        read.set(|_| Ok(gog_list(2, 5)));
        assert_eq!(
            svc.get(&id).await.and_then(|info| info.provider),
            Some(AchievementsProvider::Gog)
        );
        assert!(!known_without_store(&fx, &id));
        assert_eq!(fx.counts(&id), Some((2, 5)));
        svc.store_signed_out("gog");
        assert_eq!(fx.counts(&id), None);
    }

    #[tokio::test]
    async fn leaves_a_gog_game_with_a_steam_app_id_to_steam() {
        let fx = Fixture::new().await;
        let with_steam = add_gog_with(&fx, json!({ "gogProductId": GOG_ID, "steamAppId": 22380 }));
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(StoreRead::Unknown));
        let svc = gog_service(&fx, &read);
        svc.sync_store("gog").await;
        assert_eq!(read.count(), 0);
        assert_eq!(fx.source(&with_steam, GOG_ACHIEVEMENTS_SOURCE), None);
    }

    #[tokio::test]
    async fn does_not_stop_on_a_failed_read_of_one_game_it_tries_again_later() {
        let fx = Fixture::new().await;
        let id = add_gog(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(gog_list(3, 9)));
        read.push_once(at_once(|_| Err(http_error("HTTP 500", 500, "https://gog"))));
        let svc = fx.create(AchievementsOptions {
            steam_backoff_ms: Some(20),
            ..gog_options(&read)
        });
        svc.sync_store("gog").await;
        // The failed read waits its turn, then goes through by itself.
        until(|| fx.unlocked(&id) == Some(3)).await;
        assert_eq!(read.count(), 2);
    }
}

mod epic_achievements {
    use super::*;

    const SANDBOX: &str = "min";

    fn epic_game(name: &str, extra: Value) -> ScannedGame {
        scanned(json!({
            "source": "epic",
            "externalId": name,
            "platformId": "epic",
            "title": name,
            "launch": { "kind": "uri", "uri": format!("com.epicgames.launcher://apps/{name}") },
            "extra": extra
        }))
    }

    fn add_epic(fx: &Fixture) -> String {
        fx.scan_one(
            SourceId::Epic,
            epic_game("Hades", json!({ "epicNamespace": SANDBOX })),
        )
    }

    fn add_epic_with_steam(fx: &Fixture) -> String {
        fx.scan_one(
            SourceId::Epic,
            epic_game(
                "Hades",
                json!({ "epicNamespace": SANDBOX, "steamAppId": 1145360 }),
            ),
        )
    }

    fn epic_list(unlocked: i64, total: i64) -> StoreRead {
        store_list(AchievementsProvider::Epic, unlocked, total)
    }

    fn epic_options(read: &Arc<StoreReadMock>) -> AchievementsOptions {
        AchievementsOptions {
            epic_read: as_fn!(read, 2),
            store_start_delay_ms: Some(0),
            store_scan_gap_ms: Some(0),
            ..Default::default()
        }
    }

    fn epic_service(fx: &Fixture, read: &Arc<StoreReadMock>) -> AchievementsService {
        fx.create(epic_options(read))
    }

    fn scan_call() -> (String, StoreReadPriority) {
        (SANDBOX.to_string(), StoreReadPriority::Scan)
    }

    fn page_call() -> (String, StoreReadPriority) {
        (SANDBOX.to_string(), StoreReadPriority::Page)
    }

    async fn provider_of(svc: &AchievementsService, id: &str) -> Option<AchievementsProvider> {
        svc.get(id).await?.provider
    }

    #[tokio::test]
    async fn reads_an_epic_game_once_when_it_joins_the_library_then_only_after_it_is_played() {
        let fx = Fixture::new().await;
        let id = add_epic(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(epic_list(4, 49)));
        let svc = epic_service(&fx, &read);
        svc.sync_store("epic").await;
        assert!(read.calls().contains(&scan_call()));
        assert_eq!(fx.counts(&id), Some((4, 49)));
        assert_eq!(fx.source(&id, EPIC_ACHIEVEMENTS_SOURCE), text(SANDBOX));
        svc.sync_store("epic").await;
        // A GOG sync reads no Epic game.
        svc.sync_store("gog").await;
        assert_eq!(read.count(), 1);
        read.set(|_| Ok(epic_list(7, 49)));
        svc.played(&id, &iso(date_now() + 1000));
        until(|| fx.unlocked(&id) == Some(7)).await;
        assert_eq!(read.count(), 2);
    }

    #[tokio::test]
    async fn waits_while_epic_is_signed_out_and_reads_once_signed_in() {
        let fx = Fixture::new().await;
        let id = add_epic(&fx);
        let signed_in = flag(false);
        let read = signed_in_read(&signed_in, epic_list(1, 3));
        let svc = epic_service(&fx, &read);
        svc.sync_store("epic").await;
        assert_eq!(fx.counts(&id), None);
        svc.kick();
        sleep(30).await;
        assert_eq!(read.count(), 1);
        set_flag(&signed_in, true);
        svc.sync_store("epic").await;
        assert_eq!(fx.counts(&id), Some((1, 3)));
    }

    #[tokio::test]
    async fn marks_a_game_epic_has_no_achievements_for_keeps_the_mark_on_sign_out_and_drops_the_counts(
    ) {
        let fx = Fixture::new().await;
        let id = add_epic(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(StoreRead::None));
        let svc = epic_service(&fx, &read);
        svc.sync_store("epic").await;
        assert!(known_without_store(&fx, &id));
        read.set(|_| Ok(epic_list(2, 5)));
        assert_eq!(
            provider_of(&svc, &id).await,
            Some(AchievementsProvider::Epic)
        );
        assert_eq!(read.calls().last(), Some(&page_call()));
        assert_eq!(fx.counts(&id), Some((2, 5)));
        svc.store_signed_out("epic");
        assert_eq!(fx.counts(&id), None);
        // A GOG sign-out leaves Epic's counts alone.
        svc.get(&id).await;
        assert!(fx.counts(&id).is_some());
        svc.store_signed_out("gog");
        assert!(fx.counts(&id).is_some());
    }

    #[tokio::test]
    async fn shows_epics_for_an_epic_copy_with_a_steam_app_id_play_starts_it_the_steam_scan_leaves_it_alone(
    ) {
        let fx = Fixture::new().await;
        let id = add_epic_with_steam(&fx);
        // Counts the Steam scan wrote before Epic's were read belong to the Steam copy: they leave the card.
        fx.apply_quietly(
            &id,
            json!({
                "achievements": { "unlocked": 40, "total": 49, "updatedAt": iso_now() },
                "sources": { (STEAM_ACHIEVEMENTS_SOURCE): "1145360" }
            }),
        );
        let steam_progress = progress_mock(&[]);
        let steam_count = count_mock(Some(5));
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(StoreRead::SignedOut));
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_count: as_fn!(steam_count, 1),
            ..epic_options(&read)
        });
        svc.use_steam_account(token());
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 0);
        assert_eq!(steam_count.count(), 0);
        svc.sync_store("epic").await;
        assert!(read.calls().contains(&scan_call()));
        assert_eq!(fx.counts(&id), None);
        assert_eq!(fx.source(&id, STEAM_ACHIEVEMENTS_SOURCE), None);
        // Epic's counts, once read, are not taken by a Steam sign-out.
        read.set(|_| Ok(epic_list(3, 49)));
        assert_eq!(
            provider_of(&svc, &id).await,
            Some(AchievementsProvider::Epic)
        );
        svc.steam_signed_out();
        assert_eq!(fx.counts(&id), Some((3, 49)));
    }

    #[tokio::test]
    async fn keeps_steams_for_an_epic_copy_with_a_steam_app_id_while_epic_is_signed_out_epics_once_signed_in(
    ) {
        let fx = Fixture::new().await;
        let id = add_epic_with_steam(&fx);
        fx.set_steam_key();
        let epic_in = flag(false);
        let steam_progress = progress_mock(&[(1145360, 40, 49)]);
        let steam_game = game_mock(Some(list_info(40, 49)));
        let read = signed_in_read(&epic_in, epic_list(3, 49));
        let svc = fx.create(AchievementsOptions {
            steam_progress: as_fn!(steam_progress, 2),
            steam_game: as_fn!(steam_game, 2),
            ..epic_options(&read)
        });
        svc.use_epic_account(
            Arc::new(|_refresh| async { Ok(None) }.boxed()),
            Some({
                let epic_in = epic_in.clone();
                Arc::new(move || is_set(&epic_in))
            }),
        );
        // Signed out of Epic: the Steam scan reads the game, and a pass of the Epic scan takes nothing off the card.
        svc.sync_steam().await;
        assert_eq!(steam_progress.count(), 1);
        assert_eq!(fx.counts(&id), Some((40, 49)));
        svc.kick();
        sleep(30).await;
        assert_eq!(fx.counts(&id), Some((40, 49)));
        // The page shows Steam's list (Steam's own answer), not Epic's sign-in hint.
        assert_eq!(svc.get(&id).await, Some(list_info(40, 49)));
        assert!(steam_game.calls().iter().any(|c| c.0 == 1145360));
        assert!(!read.calls().contains(&page_call()));
        // Signed in: Epic's replace Steam's.
        set_flag(&epic_in, true);
        svc.sync_store("epic").await;
        assert!(read.calls().contains(&scan_call()));
        assert_eq!(fx.counts(&id), Some((3, 49)));
        assert_eq!(fx.source(&id, STEAM_ACHIEVEMENTS_SOURCE), None);
        assert_eq!(
            provider_of(&svc, &id).await,
            Some(AchievementsProvider::Epic)
        );
        // Signed out again: Epic's leave the card and the Steam scan reads the game anew.
        set_flag(&epic_in, false);
        svc.store_signed_out("epic");
        until(|| fx.unlocked(&id) == Some(40)).await;
        assert_eq!(steam_progress.count(), 2);
    }

    #[tokio::test]
    async fn reads_nothing_before_the_start_up_wait_even_when_an_owned_import_syncs_it() {
        let fx = Fixture::new().await;
        add_epic(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(epic_list(1, 2)));
        let svc = fx.create(AchievementsOptions {
            store_start_delay_ms: Some(60_000),
            ..epic_options(&read)
        });
        svc.sync_store("epic").await;
        sleep(20).await;
        assert_eq!(read.count(), 0);
    }

    #[tokio::test]
    async fn pauses_the_whole_scan_when_epic_is_out_of_reach_for_everyone_and_goes_on_by_itself() {
        let fx = Fixture::new().await;
        let a = add_epic(&fx);
        let b = fx.scan_one(
            SourceId::Epic,
            epic_game("Other", json!({ "epicNamespace": "other" })),
        );
        let read: Arc<StoreReadMock> =
            Mock::new(|_| Err(http_error("Epic sign-in could not be refreshed", 0, "x")));
        let svc = fx.create(AchievementsOptions {
            steam_backoff_ms: Some(20),
            ..epic_options(&read)
        });
        svc.sync_store("epic").await;
        // One request, not one per game; nothing waits for a sign-in.
        assert_eq!(read.count(), 1);
        read.set(|_| Ok(epic_list(1, 2)));
        let total = |id: &str| fx.counts(id).map(|(_, total)| total);
        until(|| total(&a) == Some(2) && total(&b) == Some(2)).await;
    }

    #[tokio::test]
    async fn leaves_an_epic_game_without_a_sandbox_id_to_steam_as_before() {
        let fx = Fixture::new().await;
        let id = fx.scan_one(SourceId::Epic, epic_with_appid());
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(epic_list(1, 2)));
        let svc = epic_service(&fx, &read);
        svc.sync_store("epic").await;
        assert_eq!(read.count(), 0);
        assert_eq!(fx.source(&id, EPIC_ACHIEVEMENTS_SOURCE), None);
    }

    #[tokio::test]
    async fn does_not_stop_on_a_failed_read_of_one_game_it_tries_again_later() {
        let fx = Fixture::new().await;
        let id = add_epic(&fx);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(epic_list(3, 9)));
        read.push_once(at_once(|_| {
            Err(http_error("HTTP 500", 500, "https://epic"))
        }));
        let svc = fx.create(AchievementsOptions {
            steam_backoff_ms: Some(20),
            ..epic_options(&read)
        });
        svc.sync_store("epic").await;
        until(|| fx.unlocked(&id) == Some(3)).await;
        assert_eq!(read.count(), 2);
    }

    #[tokio::test]
    async fn reads_nothing_while_a_game_runs_and_goes_on_when_it_ends() {
        let fx = Fixture::new().await;
        let id = add_epic(&fx);
        let running = flag(true);
        let read: Arc<StoreReadMock> = Mock::new(|_| Ok(epic_list(1, 2)));
        let svc = fx.create_with(epic_options(&read), game_running(&running));
        svc.sync_store("epic").await;
        assert_eq!(read.count(), 0);
        set_flag(&running, false);
        svc.played("other", &iso_now());
        until(|| fx.counts(&id).map(|(_, total)| total) == Some(2)).await;
    }
}
