// The fakes and the harness of the metadata service's tests (metadata-service.test.ts, .missing-art.test.ts and
// .game-database.test.ts each had a copy of their own). Values are written as JSON, as the TS tests wrote objects.
use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, GameMetadataStatus, MediaKind, MetadataCandidate, MetadataProgress,
    MetadataProgressStatus, PlayOutEvent, PlayOutEventName, ScannedGame, ScraperId, Settings,
    SourceId,
};
use serde::Serialize;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::watch;
use tokio::time::sleep;

use crate::events::EventBus;
use crate::game_database::service::GameDatabaseLookup;
use crate::logger::Logger;
use crate::scrapers::cover_lane::LocalArtLookup;
use crate::scrapers::hltb::HltbTimes;
use crate::scrapers::hltb_times::{HltbTimesLookup, HltbTimesOutcome};
use crate::scrapers::image_cache::{safe_game_id, ImageCache, ImageCacheStub};
use crate::scrapers::metadata_service::{
    create_metadata_service, HltbLookupFn, MetadataService, MetadataServiceBatchOptions,
    MetadataServiceOptions, SteamPlayersFn,
};
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSeed, ArtSourceId, DirectArtSource,
    MediaPolicy, MetadataDeps, ScrapedResult, Scraper, ScraperRecord,
};
use crate::services::library_service::{ApplyMetadataOptions, ApplyMetadataUpdate, LibraryService};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;
use crate::store::settings_store::SettingsStore;

pub async fn sleep_ms(ms: u64) {
    sleep(Duration::from_millis(ms)).await;
}

/// `new Date(Date.now() - msAgo).toISOString()`.
pub fn iso_ago(ms_ago: i64) -> String {
    iso(chrono::Utc::now().timestamp_millis() - ms_ago)
}

/// `new Date(at).toISOString()`.
pub fn iso(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .expect("a valid time")
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `Date.parse(text)`.
pub fn parse_ms(text: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(text)
        .expect("a valid date")
        .timestamp_millis()
}

// ---------------------------------------------------------------------------
// expect(..).toMatchObject / toEqual
// ---------------------------------------------------------------------------

/// `expect.any(String)` inside an expected value.
pub const ANY: &str = "<any string>";

fn mismatch(actual: &Value, expected: &Value, subset: bool, path: &str) -> Option<String> {
    let differs = || Some(format!("{path}: expected {expected}, got {actual}"));
    match (actual, expected) {
        (Value::String(_), Value::String(text)) if text == ANY => None,
        (Value::Number(a), Value::Number(b)) => {
            if a.as_f64() == b.as_f64() {
                None
            } else {
                differs()
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return differs();
            }
            a.iter()
                .zip(b)
                .enumerate()
                .find_map(|(i, (a, b))| mismatch(a, b, subset, &format!("{path}[{i}]")))
        }
        (Value::Object(a), Value::Object(b)) => {
            if !subset {
                if let Some(extra) = a.keys().find(|key| !b.contains_key(*key)) {
                    return Some(format!("{path}.{extra}: not expected, got {}", a[extra]));
                }
            }
            b.iter().find_map(|(key, expected)| match a.get(key) {
                Some(actual) => mismatch(actual, expected, subset, &format!("{path}.{key}")),
                None => Some(format!("{path}.{key}: expected {expected}, got nothing")),
            })
        }
        _ if actual == expected => None,
        _ => differs(),
    }
}

fn to_json(value: &(impl Serialize + ?Sized)) -> Value {
    serde_json::to_value(value).expect("serializable")
}

/// `expect(actual).toMatchObject(expected)`.
#[track_caller]
pub fn assert_match(actual: &(impl Serialize + ?Sized), expected: Value) {
    let actual = to_json(actual);
    if let Some(why) = mismatch(&actual, &expected, true, "value") {
        panic!("{why}\nin {actual:#}");
    }
}

/// `expect(actual).toEqual(expected)`.
#[track_caller]
pub fn assert_same(actual: &(impl Serialize + ?Sized), expected: Value) {
    let actual = to_json(actual);
    if let Some(why) = mismatch(&actual, &expected, false, "value") {
        panic!("{why}\nin {actual:#}");
    }
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// `{ ...base, ...patch }`; a null in `patch` is a field set to undefined.
pub fn merged(mut base: Value, patch: Value) -> Value {
    if let (Some(base), Value::Object(patch)) = (base.as_object_mut(), patch) {
        for (key, value) in patch {
            if value.is_null() {
                base.remove(&key);
            } else {
                base.insert(key, value);
            }
        }
    }
    base
}

pub fn scanned(overrides: Value) -> ScannedGame {
    let base = json!({
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Steam\\steamapps\\common\\Portal 2" },
        "extra": { "steamAppId": 620 }
    });
    serde_json::from_value(merged(base, overrides)).expect("a valid scanned game")
}

/// A game of `scanned` with another app id and title.
pub fn steam_scan(app_id: i64, title: &str) -> ScannedGame {
    scanned(json!({
        "externalId": app_id.to_string(),
        "title": title,
        "extra": { "steamAppId": app_id }
    }))
}

/// `scanned({ ...EPIC_GAME, ...overrides })`.
pub fn epic_with(overrides: Value) -> ScannedGame {
    scanned(merged(
        json!({
            "source": "epic",
            "externalId": "hades",
            "platformId": "epic",
            "title": "Hades",
            "launch": { "kind": "uri", "uri": "com.epicgames.launcher://apps/hades" }
        }),
        overrides,
    ))
    .without_extra()
}

pub fn epic_game() -> ScannedGame {
    epic_with(json!({}))
}

pub fn rom_game() -> ScannedGame {
    scanned(json!({
        "source": "rom",
        "externalId": "snes/Super Mario World (USA).sfc",
        "platformId": "snes",
        "title": "Super Mario World",
        "launch": {
            "kind": "emulator",
            "systemId": "snes",
            "romPath": "D:\\ROMs\\snes\\Super Mario World (USA).sfc"
        },
        "tracking": { "mode": "spawned" }
    }))
    .without_extra()
}

/// A ROM as the TS tests wrote it: `scanned({ source: 'rom', externalId, platformId, title, extra: undefined })`.
pub fn rom_scan(external_id: &str, platform_id: &str, title: &str) -> ScannedGame {
    scanned(json!({
        "source": "rom",
        "externalId": external_id,
        "platformId": platform_id,
        "title": title
    }))
    .without_extra()
}

trait WithoutExtra {
    fn without_extra(self) -> Self;
}

impl WithoutExtra for ScannedGame {
    fn without_extra(mut self) -> Self {
        self.extra = None;
        self
    }
}

pub fn candidate(value: Value) -> MetadataCandidate {
    serde_json::from_value(value).expect("a valid candidate")
}

/// `{ scraper, externalId, title }`.
pub fn found(scraper: ScraperId, external_id: &str, title: &str) -> MetadataCandidate {
    candidate(json!({ "scraper": scraper, "externalId": external_id, "title": title }))
}

/// A `ScrapedResult`: `metadata` and `media` default to `{}`.
pub fn scraped(value: Value) -> ScrapedResult {
    let base = json!({ "metadata": {}, "media": {} });
    serde_json::from_value(merged(base, value)).expect("a valid result")
}

pub fn seed_url(game_id: &str, kind: ArtKind, url: &str) -> ArtSeed {
    ArtSeed {
        game_id: game_id.to_string(),
        kind,
        path: None,
        url: Some(url.to_string()),
    }
}

pub fn seed_path(game_id: &str, kind: ArtKind, path: &Path) -> ArtSeed {
    ArtSeed {
        game_id: game_id.to_string(),
        kind,
        path: Some(path.to_string_lossy().into_owned()),
        url: None,
    }
}

pub fn hltb_times(value: Value) -> HltbTimes {
    serde_json::from_value(value).expect("valid times")
}

pub fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

/// `[...list].sort()`.
pub fn sorted<T: Ord>(list: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut list: Vec<T> = list.into_iter().collect();
    list.sort();
    list
}

// ---------------------------------------------------------------------------
// Fake scraper
// ---------------------------------------------------------------------------

type CandidatesFn = Arc<dyn Fn(&Game, Option<&str>) -> Vec<MetadataCandidate> + Send + Sync>;
type ResultFn = Arc<dyn Fn(&Game, &MetadataCandidate) -> ScrapedResult + Send + Sync>;
type FlagFn = Arc<dyn Fn() -> bool + Send + Sync>;
type ErrorFn = Arc<dyn Fn() -> Option<anyhow::Error> + Send + Sync>;
type BeforeFn = Arc<dyn Fn(&Game) -> BoxFuture<'static, ()> + Send + Sync>;

// PORT-NOTE: the TS fake's `titles` and `idMatch` options were used by no test of these files; they are left out.
#[derive(Clone, Default)]
struct FakeScraperOptions {
    configured: Option<FlagFn>,
    available: Option<FlagFn>,
    /// Candidates per search; receives the query so tests can assert on it.
    candidates: Option<CandidatesFn>,
    result: Option<ResultFn>,
    delay_ms: u64,
    search_error: Option<ErrorFn>,
    fetch_error: Option<String>,
    media_policy: Option<MediaPolicy>,
    /// Awaited before a search counts (the tests that wrapped `scraper.search`).
    before_search: Option<BeforeFn>,
    /// Run when a fetch starts (the tests that wrapped `scraper.fetch`).
    before_fetch: Option<BeforeFn>,
    /// `recordsOf`: title per recorded id, or the error it throws.
    records: Option<Result<Vec<(String, String)>, String>>,
    /// `yearOf`: year per id (absent: none), or the error it throws.
    years: Option<HashMap<String, Result<i32, String>>>,
}

#[derive(Debug, Clone, Default)]
pub struct Calls {
    pub search: usize,
    pub fetch: usize,
    pub queries: Vec<Option<String>>,
    pub fetched: Vec<MetadataCandidate>,
    /// The `kinds` each fetch was asked for.
    pub kinds: Vec<Option<Vec<ArtKind>>>,
    /// The ids of each `recordsOf` request.
    pub records_asked: Vec<Vec<String>>,
    /// The ids `yearOf` was asked about.
    pub years_asked: Vec<String>,
}

pub struct FakeScraper {
    id: ScraperId,
    options: Mutex<FakeScraperOptions>,
    pub calls: Mutex<Calls>,
}

thread_local! {
    // Every test runs on its own thread (current-thread runtime).
    static CONCURRENT: Cell<usize> = const { Cell::new(0) };
    static MAX_CONCURRENT: Cell<usize> = const { Cell::new(0) };
}

/// The most searches that ran at once since the harness was made.
pub fn max_concurrent() -> usize {
    MAX_CONCURRENT.get()
}

struct Running;

impl Running {
    fn start() -> Self {
        CONCURRENT.set(CONCURRENT.get() + 1);
        MAX_CONCURRENT.set(MAX_CONCURRENT.get().max(CONCURRENT.get()));
        Running
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        CONCURRENT.set(CONCURRENT.get().saturating_sub(1));
    }
}

impl FakeScraper {
    pub fn new(id: ScraperId) -> Self {
        FakeScraper {
            id,
            options: Mutex::default(),
            calls: Mutex::default(),
        }
    }

    pub fn arc(self) -> Arc<Self> {
        Arc::new(self)
    }

    pub fn configured(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.options.get_mut().configured = Some(Arc::new(f));
        self
    }

    pub fn available(mut self, f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.options.get_mut().available = Some(Arc::new(f));
        self
    }

    pub fn candidates(
        mut self,
        f: impl Fn(&Game, Option<&str>) -> Vec<MetadataCandidate> + Send + Sync + 'static,
    ) -> Self {
        self.options.get_mut().candidates = Some(Arc::new(f));
        self
    }

    pub fn result(
        mut self,
        f: impl Fn(&Game, &MetadataCandidate) -> ScrapedResult + Send + Sync + 'static,
    ) -> Self {
        self.options.get_mut().result = Some(Arc::new(f));
        self
    }

    /// The same result for every game, as JSON.
    pub fn gives(self, value: Value) -> Self {
        let result = scraped(value);
        self.result(move |_, _| result.clone())
    }

    pub fn delay(mut self, ms: u64) -> Self {
        self.options.get_mut().delay_ms = ms;
        self
    }

    pub fn search_error(self, message: &str) -> Self {
        self.set_search_error(Some(message));
        self
    }

    pub fn search_error_with(
        mut self,
        f: impl Fn() -> Option<anyhow::Error> + Send + Sync + 'static,
    ) -> Self {
        self.options.get_mut().search_error = Some(Arc::new(f));
        self
    }

    /// `opts.searchError = message` while the service runs.
    pub fn set_search_error(&self, message: Option<&str>) {
        self.options.lock().search_error = message.map(|message| {
            let message = message.to_string();
            let error: ErrorFn = Arc::new(move || Some(anyhow::anyhow!("{message}")));
            error
        });
    }

    pub fn fetch_error(mut self, message: &str) -> Self {
        self.options.get_mut().fetch_error = Some(message.to_string());
        self
    }

    pub fn media_policy(mut self, policy: MediaPolicy) -> Self {
        self.options.get_mut().media_policy = Some(policy);
        self
    }

    pub fn before_search(
        mut self,
        f: impl Fn(&Game) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.options.get_mut().before_search = Some(Arc::new(f));
        self
    }

    pub fn before_fetch(
        mut self,
        f: impl Fn(&Game) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.options.get_mut().before_fetch = Some(Arc::new(f));
        self
    }

    pub fn records(mut self, records: Result<&[(&str, &str)], &str>) -> Self {
        self.options.get_mut().records = Some(match records {
            Ok(list) => Ok(list
                .iter()
                .map(|(id, title)| (id.to_string(), title.to_string()))
                .collect()),
            Err(message) => Err(message.to_string()),
        });
        self
    }

    pub fn years(mut self, years: &[(&str, Result<i32, &str>)]) -> Self {
        self.options.get_mut().years = Some(
            years
                .iter()
                .map(|(id, year)| (id.to_string(), year.map_err(str::to_string)))
                .collect(),
        );
        self
    }

    pub fn searches(&self) -> usize {
        self.calls.lock().search
    }

    pub fn fetches(&self) -> usize {
        self.calls.lock().fetch
    }

    /// `calls.fetched.map((c) => c.externalId)`.
    pub fn fetched_ids(&self) -> Vec<String> {
        let calls = self.calls.lock();
        calls
            .fetched
            .iter()
            .map(|c| c.external_id.clone())
            .collect()
    }

    pub fn records_asked(&self) -> Vec<Vec<String>> {
        self.calls.lock().records_asked.clone()
    }

    pub fn years_asked(&self) -> Vec<String> {
        self.calls.lock().years_asked.clone()
    }

    fn options(&self) -> FakeScraperOptions {
        self.options.lock().clone()
    }
}

#[async_trait]
impl Scraper for FakeScraper {
    fn id(&self) -> ScraperId {
        self.id
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        self.options().configured.is_none_or(|f| f())
    }

    async fn year_of(
        &self,
        external_id: &str,
        _settings: &Settings,
    ) -> Option<anyhow::Result<Option<i32>>> {
        let years = self.options().years?;
        self.calls.lock().years_asked.push(external_id.to_string());
        Some(match years.get(external_id) {
            Some(Ok(year)) => Ok(Some(*year)),
            Some(Err(message)) => Err(anyhow::anyhow!("{message}")),
            None => Ok(None),
        })
    }

    async fn records_of(
        &self,
        external_ids: &[String],
        _settings: &Settings,
    ) -> Option<anyhow::Result<IndexMap<String, ScraperRecord>>> {
        let records = self.options().records?;
        self.calls.lock().records_asked.push(external_ids.to_vec());
        Some(match records {
            Ok(list) => Ok(list
                .into_iter()
                .filter(|(id, _)| external_ids.contains(id))
                .map(|(id, title)| (id, ScraperRecord { title }))
                .collect()),
            Err(message) => Err(anyhow::anyhow!("{message}")),
        })
    }

    async fn search(
        &self,
        game: &Game,
        _settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let before = self.options().before_search;
        if let Some(before) = before {
            before(game).await;
        }
        {
            let mut calls = self.calls.lock();
            calls.search += 1;
            calls.queries.push(query.map(str::to_string));
        }
        let _running = Running::start();
        let delay_ms = self.options().delay_ms;
        if delay_ms > 0 {
            sleep_ms(delay_ms).await;
        }
        let options = self.options();
        if let Some(err) = options.search_error.and_then(|f| f()) {
            return Err(err);
        }
        Ok(match options.candidates {
            Some(candidates) => candidates(game, query),
            None => vec![found(self.id, &format!("{}-1", self.id), &game.title)],
        })
    }

    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        _settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let options = self.options();
        if let Some(before) = &options.before_fetch {
            before(game).await;
        }
        {
            let mut calls = self.calls.lock();
            calls.fetch += 1;
            calls.fetched.push(candidate.clone());
            calls.kinds.push(kinds.map(<[ArtKind]>::to_vec));
        }
        if let Some(message) = options.fetch_error {
            return Err(anyhow::anyhow!("{message}"));
        }
        Ok(match options.result {
            Some(result) => result(game, candidate),
            None => ScrapedResult::default(),
        })
    }

    /// The real SteamGridDB scraper declares the kinds it can supply; the fake does the same.
    fn art_kinds(&self) -> Option<&'static [ArtKind]> {
        (self.id == ScraperId::Steamgriddb).then_some(&[
            ArtKind::Cover,
            ArtKind::Hero,
            ArtKind::Logo,
            ArtKind::Icon,
        ])
    }

    fn media_policy(&self) -> Option<MediaPolicy> {
        self.options().media_policy
    }

    fn available(&self) -> bool {
        self.options().available.is_none_or(|f| f())
    }
}

// ---------------------------------------------------------------------------
// Fake image cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Import {
    pub game_id: String,
    pub kind: MediaKind,
    pub url: String,
    pub policy: Option<MediaPolicy>,
}

type DuringFn = Box<dyn Fn(String, Option<MediaPolicy>) -> BoxFuture<'static, ()> + Send + Sync>;

pub struct FakeImageCache {
    pub imports: Mutex<Vec<Import>>,
    /// (game id, kind, path)
    pub copies: Mutex<Vec<(String, MediaKind, PathBuf)>>,
    pub removed: Mutex<Vec<(String, Option<MediaKind>)>>,
    failing: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// Runs inside every download, before it answers (tests that need to act while one is in flight).
    during: Option<DuringFn>,
    /// Whether a local copy lands (the missing-art tests' cache copies nothing).
    copies_land: bool,
}

impl FakeImageCache {
    pub fn new() -> Arc<Self> {
        Self::failing(|_| false)
    }

    pub fn failing(failing: impl Fn(&str) -> bool + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self::build(Box::new(failing), None, true))
    }

    pub fn during(
        failing: impl Fn(&str) -> bool + Send + Sync + 'static,
        during: impl Fn(String, Option<MediaPolicy>) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self::build(Box::new(failing), Some(Box::new(during)), true))
    }

    /// The missing-art tests' cache: a '/gone/' URL fails and local files are not copied.
    pub fn remote_only() -> Arc<Self> {
        Arc::new(Self::build(
            Box::new(|url| url.contains("/gone/")),
            None,
            false,
        ))
    }

    /// The game database tests' cache: nothing ever lands.
    pub fn empty() -> Arc<Self> {
        Arc::new(Self::build(Box::new(|_| true), None, false))
    }

    fn build(
        failing: Box<dyn Fn(&str) -> bool + Send + Sync>,
        during: Option<DuringFn>,
        copies_land: bool,
    ) -> Self {
        FakeImageCache {
            imports: Mutex::default(),
            copies: Mutex::default(),
            removed: Mutex::default(),
            failing,
            during,
            copies_land,
        }
    }

    /// `imports.map((i) => i.url)`.
    pub fn urls(&self) -> Vec<String> {
        self.imports.lock().iter().map(|i| i.url.clone()).collect()
    }

    /// The URLs of the imports `keep` accepts.
    pub fn urls_where(&self, keep: impl Fn(&Import) -> bool) -> Vec<String> {
        let imports = self.imports.lock();
        imports
            .iter()
            .filter(|i| keep(i))
            .map(|i| i.url.clone())
            .collect()
    }

    pub fn covers(&self) -> Vec<String> {
        self.urls_where(|i| i.kind == MediaKind::Cover)
    }
}

#[async_trait]
impl ImageCacheStub for FakeImageCache {
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
        index: Option<i64>,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        self.imports.lock().push(Import {
            game_id: game_id.to_string(),
            kind,
            url: url.to_string(),
            policy: policy.cloned(),
        });
        if let Some(during) = &self.during {
            during(url.to_string(), policy.cloned()).await;
        }
        if (self.failing)(url) {
            return None;
        }
        let index = index.map(|index| format!("-{index}")).unwrap_or_default();
        Some(format!(
            "media://cache/{}/{kind}{index}.jpg?v=1",
            safe_game_id(game_id)
        ))
    }

    async fn import_local(&self, game_id: &str, kind: MediaKind, path: &Path) -> Option<String> {
        self.copies
            .lock()
            .push((game_id.to_string(), kind, path.to_path_buf()));
        self.copies_land
            .then(|| format!("media://cache/{}/{kind}.png?v=local", safe_game_id(game_id)))
    }

    async fn remove(&self, game_id: &str, kind: Option<MediaKind>) {
        self.removed.lock().push((game_id.to_string(), kind));
    }
}

// ---------------------------------------------------------------------------
// Fake art sources
// ---------------------------------------------------------------------------

pub fn art_url(kind: ArtKind, source: ArtSourceId, url: &str) -> ArtCandidate {
    ArtCandidate {
        kind,
        source,
        path: None,
        url: Some(url.to_string()),
        width: None,
        height: None,
        policy: None,
    }
}

pub fn art_path(
    kind: ArtKind,
    source: ArtSourceId,
    path: &Path,
    size: Option<(u32, u32)>,
) -> ArtCandidate {
    ArtCandidate {
        kind,
        source,
        path: Some(path.to_string_lossy().into_owned()),
        url: None,
        width: size.map(|(width, _)| width),
        height: size.map(|(_, height)| height),
        policy: None,
    }
}

/// A local registry answering from a fixed table (game id -> candidates); counts lookups and resets.
#[derive(Default)]
pub struct FakeLocalArt {
    table: HashMap<String, ArtCandidates>,
    pub lookups: Mutex<Vec<String>>,
    pub resets: Mutex<usize>,
    /// Every lookup takes this long.
    delay_ms: u64,
}

impl FakeLocalArt {
    pub fn new(covers: Vec<(&str, ArtCandidate)>) -> Arc<Self> {
        Arc::new(FakeLocalArt {
            table: covers
                .into_iter()
                .map(|(id, c)| (id.to_string(), IndexMap::from([(c.kind, vec![c])])))
                .collect(),
            ..Default::default()
        })
    }

    /// Nothing for any game, after `delay_ms`.
    pub fn slow(delay_ms: u64) -> Arc<Self> {
        Arc::new(FakeLocalArt {
            delay_ms,
            ..Default::default()
        })
    }

    pub fn resets(&self) -> usize {
        *self.resets.lock()
    }
}

#[async_trait]
impl LocalArtLookup for FakeLocalArt {
    async fn lookup(
        &self,
        game: &Game,
        _ids: &ArtIds,
        _kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        self.lookups.lock().push(game.id.clone());
        if self.delay_ms > 0 {
            sleep_ms(self.delay_ms).await;
        }
        Ok(self.table.get(&game.id).cloned().unwrap_or_default())
    }

    fn reset(&self) {
        *self.resets.lock() += 1;
    }
}

/// A direct source answering from a table of URLs per game id; records every `candidates` batch.
pub struct FakeDirect {
    id: ArtSourceId,
    /// `{ gameId: { kind: [url] } }`
    urls: Value,
    batch_size: usize,
    has_id_for: Option<fn(&ArtIds) -> bool>,
    pub batches: Mutex<Vec<Vec<String>>>,
}

impl FakeDirect {
    pub fn new(id: ArtSourceId, urls: Value, batch_size: usize) -> Arc<Self> {
        Self::with_ids(id, urls, batch_size, None)
    }

    pub fn with_ids(
        id: ArtSourceId,
        urls: Value,
        batch_size: usize,
        has_id_for: Option<fn(&ArtIds) -> bool>,
    ) -> Arc<Self> {
        Arc::new(FakeDirect {
            id,
            urls,
            batch_size,
            has_id_for,
            batches: Mutex::default(),
        })
    }
}

#[async_trait]
impl DirectArtSource for FakeDirect {
    fn id(&self) -> ArtSourceId {
        self.id
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn batch_size(&self) -> usize {
        self.batch_size
    }

    fn has_id_for(&self, ids: &ArtIds) -> Option<bool> {
        self.has_id_for.map(|f| f(ids))
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        self.batches
            .lock()
            .push(games.iter().map(|g| g.game.id.clone()).collect());
        let mut out = IndexMap::new();
        for ArtGame { game, .. } in games {
            let Some(row) = self.urls.get(&game.id) else {
                continue;
            };
            let mut found = ArtCandidates::new();
            for kind in kinds {
                let Some(urls) = row.get(kind.as_str()).and_then(Value::as_array) else {
                    continue;
                };
                found.insert(
                    *kind,
                    urls.iter()
                        .filter_map(Value::as_str)
                        .map(|url| art_url(*kind, self.id, url))
                        .collect(),
                );
            }
            out.insert(game.id.clone(), found);
        }
        Ok(out)
    }
}

/// A minimal PNG header (signature + IHDR) the sniffer reads as w x h RGBA; padded past the 64-byte floor.
pub async fn write_png(path: PathBuf, width: u32, height: u32) -> PathBuf {
    let mut buf = vec![0u8; 96];
    buf[..12].copy_from_slice(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13]);
    buf[12..16].copy_from_slice(b"IHDR");
    buf[16..20].copy_from_slice(&width.to_be_bytes());
    buf[20..24].copy_from_slice(&height.to_be_bytes());
    buf[24] = 8;
    buf[25] = 6;
    write_file(&path, &buf).await;
    path
}

pub async fn write_file(path: &Path, data: &[u8]) {
    let dir = path.parent().expect("a folder");
    tokio::fs::create_dir_all(dir).await.expect("created");
    tokio::fs::write(path, data).await.expect("written");
}

// ---------------------------------------------------------------------------
// HLTB and player lookups
// ---------------------------------------------------------------------------

/// `hltb: async (title, year, consoles) => times`.
pub fn hltb(
    f: impl Fn(&str, Option<i64>, Option<Vec<String>>) -> Option<Value> + Send + Sync + 'static,
) -> HltbLookupFn {
    Arc::new(move |title, year, consoles| {
        let times = f(&title, year, consoles).map(hltb_times);
        async move { Ok(times) }.boxed()
    })
}

/// `hltbOutcome: async (title, year, consoles) => ({ times, failed })`.
pub fn hltb_outcome(
    f: impl Fn(&str, Option<i64>, Option<Vec<String>>) -> (Option<Value>, bool) + Send + Sync + 'static,
) -> HltbTimesLookup {
    Arc::new(move |title, year, consoles| {
        let (times, failed) = f(&title, year, consoles);
        let times = times.map(hltb_times);
        async move { Ok(HltbTimesOutcome { times, failed }) }.boxed()
    })
}

pub fn players(f: impl Fn() -> Option<i64> + Send + Sync + 'static) -> SteamPlayersFn {
    Arc::new(move |_app_id| {
        let count = f();
        async move { Ok(count) }.boxed()
    })
}

/// Records what the loggers write on this thread until it is dropped (`log.info` and `log.warn` as `vi.fn()`).
pub struct LogCapture {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    pub fn start() -> Self {
        let lines: Arc<Mutex<Vec<(tracing::Level, String)>>> = Arc::default();
        let guard = tracing::subscriber::set_default(LineRecorder(Arc::clone(&lines)));
        LogCapture {
            lines,
            _guard: guard,
        }
    }

    /// The lines of one level, in order.
    pub fn lines(&self, level: tracing::Level) -> Vec<String> {
        let lines = self.lines.lock();
        lines
            .iter()
            .filter(|(of, _)| *of == level)
            .map(|(_, line)| line.clone())
            .collect()
    }
}

struct LineRecorder(Arc<Mutex<Vec<(tracing::Level, String)>>>);

#[derive(Default)]
struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LineRecorder {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        // PlayOut's own lines only.
        if !event.metadata().target().starts_with("playout") {
            return;
        }
        let mut message = MessageVisitor::default();
        event.record(&mut message);
        self.0.lock().push((*event.metadata().level(), message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A promise a test resolves by hand (`new Promise((resolve) => (release = resolve))`).
#[derive(Clone)]
pub struct Latch(Arc<watch::Sender<bool>>);

impl Latch {
    pub fn new() -> Self {
        Latch(Arc::new(watch::Sender::new(false)))
    }

    pub fn open(&self) {
        self.0.send_replace(true);
    }

    /// Resolves once the latch is open.
    pub fn passed(&self) -> BoxFuture<'static, ()> {
        let mut open = self.0.subscribe();
        async move {
            let _ = open.wait_for(|open| *open).await;
        }
        .boxed()
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// What `createService` took besides the scrapers.
#[derive(Default)]
pub struct Extras {
    pub image_cache: Option<Arc<FakeImageCache>>,
    pub hltb: Option<HltbLookupFn>,
    /// The background re-check's lookup (failure vs "no match"); derived from `hltb` when absent.
    pub hltb_outcome: Option<HltbTimesLookup>,
    pub players: Option<SteamPlayersFn>,
    pub peak: Option<SteamPlayersFn>,
    /// Turn the resume pass on with this delay (off by default in tests).
    pub resume_delay_ms: Option<u64>,
    /// Local caches (none by default: the real registry would read this PC's Steam folder).
    pub local_art: Option<Arc<dyn LocalArtLookup>>,
    /// Direct URL sources (none by default).
    pub direct_sources: Vec<Arc<dyn DirectArtSource>>,
    pub full_lane_wait_max_ms: Option<u64>,
    pub art_progress_interval_ms: Option<i64>,
    pub changed_interval_ms: Option<u64>,
    pub game_database: Option<Arc<dyn GameDatabaseLookup>>,
}

/// The stores, the library and the last service of one test (the TS files' module variables, `beforeEach` and
/// `afterEach`).
pub struct Harness {
    pub library: Arc<LibraryService>,
    pub settings: Arc<SettingsStore>,
    pub events: Arc<EventBus>,
    pub progress: Arc<Mutex<Vec<MetadataProgress>>>,
    service: Mutex<Option<MetadataService>>,
    dir: TempDir,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.dispose();
    }
}

impl Harness {
    pub async fn new() -> Self {
        CONCURRENT.set(0);
        MAX_CONCURRENT.set(0);
        let dir = tempfile::Builder::new()
            .prefix("playout-meta-")
            .tempdir()
            .expect("a temp folder");
        let events = Arc::new(EventBus::new(None));
        let progress: Arc<Mutex<Vec<MetadataProgress>>> = Arc::default();
        let seen = Arc::clone(&progress);
        let _ = events.on(PlayOutEventName::MetadataProgress, move |event| {
            if let PlayOutEvent::MetadataProgress(p) = event {
                seen.lock().push(p.clone());
            }
        });
        let store = Arc::new(LibraryStore::new(dir.path().join("library.json")));
        let sessions = Arc::new(SessionsStore::new(dir.path().join("sessions.json")));
        let settings = Arc::new(SettingsStore::new(dir.path().join("settings.json")));
        store.load().await.expect("the library loads");
        sessions.load().await.expect("the sessions load");
        settings.load().await.expect("the settings load");
        Harness {
            library: Arc::new(LibraryService::new(store, sessions, Arc::clone(&events))),
            settings,
            events,
            progress,
            service: Mutex::new(None),
            dir,
        }
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn create(&self, scrapers: &[&Arc<FakeScraper>], extras: Extras) -> MetadataService {
        let cache = extras.image_cache.unwrap_or_else(FakeImageCache::new);
        let service = create_metadata_service(
            MetadataDeps {
                settings: Arc::clone(&self.settings),
                library: Arc::clone(&self.library),
                image_cache: Arc::new(ImageCache::stubbed(Path::new("C:\\fake\\media"), cache)),
                events: Arc::clone(&self.events),
                resources_dir: self.dir().join("resources"),
                log: Logger::silent(),
                game_database: extras.game_database,
            },
            MetadataServiceOptions {
                scrapers: Some(
                    scrapers
                        .iter()
                        .map(|s| Arc::clone(s) as Arc<dyn Scraper>)
                        .collect(),
                ),
                hltb_lookup: Some(extras.hltb.unwrap_or_else(|| hltb(|_, _, _| None))),
                hltb_lookup_outcome: extras.hltb_outcome,
                steam_current_players: Some(extras.players.unwrap_or_else(|| players(|| None))),
                steam_peak_players: Some(extras.peak.unwrap_or_else(|| players(|| None))),
                resume_pending: Some(extras.resume_delay_ms.is_some()),
                resume_delay_ms: extras.resume_delay_ms,
                local_art: Some(
                    extras
                        .local_art
                        .unwrap_or_else(|| FakeLocalArt::new(Vec::new())),
                ),
                direct_sources: Some(extras.direct_sources),
                batch: Some(MetadataServiceBatchOptions {
                    interval_ms: Some(10),
                    max_items: None,
                }),
                full_lane_wait_max_ms: extras.full_lane_wait_max_ms,
                art_progress_interval_ms: extras.art_progress_interval_ms,
                changed_interval_ms: Some(extras.changed_interval_ms.unwrap_or(10)),
                ..Default::default()
            },
        );
        *self.service.lock() = Some(service.clone());
        service
    }

    /// `service?.dispose()`: the last service made.
    pub fn dispose(&self) {
        let service = self.service.lock().take();
        if let Some(service) = service {
            service.dispose();
        }
    }

    pub fn patch_settings(&self, patch: impl FnOnce(&mut Settings)) {
        self.settings.mutate(patch);
    }

    /// HowLongToBeat off and this `artPriority`: what most tests set.
    pub fn no_hltb(&self, art_priority: &[ScraperId]) {
        self.patch_settings(|s| {
            s.scrapers.hltb.enabled = false;
            s.scrapers.art_priority = art_priority.to_vec();
        });
    }

    /// The same with a SteamGridDB key.
    pub fn sgdb_on(&self, art_priority: &[ScraperId]) {
        self.no_hltb(art_priority);
        self.patch_settings(|s| s.scrapers.steamgriddb.api_key = "k".to_string());
    }

    /// Merge a scan; the ids of the new games.
    pub fn scan(&self, source: SourceId, games: &[ScannedGame]) -> Vec<String> {
        self.library.merge_scan(source, games, None).new_game_ids
    }

    #[track_caller]
    pub fn game(&self, id: &str) -> Game {
        self.library
            .get_game(id)
            .unwrap_or_else(|| panic!("no game {id}"))
    }

    #[track_caller]
    pub fn status(&self, id: &str) -> GameMetadataStatus {
        self.game(id).metadata_status
    }

    /// `metadata.sources?.[key]`.
    #[track_caller]
    pub fn source(&self, id: &str, key: &str) -> Option<String> {
        self.game(id)
            .metadata
            .sources
            .and_then(|sources| sources.get(key).cloned())
    }

    #[track_caller]
    pub fn cover(&self, id: &str) -> Option<String> {
        self.game(id).media.cover
    }

    /// `library.applyMetadata(id, update)`: `update` as JSON.
    #[track_caller]
    pub fn apply(&self, id: &str, update: Value) {
        self.apply_with(id, update, false);
    }

    /// `library.applyMetadata(id, update, { overwrite: true })`.
    #[track_caller]
    pub fn overwrite(&self, id: &str, update: Value) {
        self.apply_with(id, update, true);
    }

    #[track_caller]
    fn apply_with(&self, id: &str, update: Value, overwrite: bool) {
        fn part<T: serde::de::DeserializeOwned>(update: &Value, key: &str) -> Option<T> {
            update
                .get(key)
                .map(|value| serde_json::from_value(value.clone()).expect("a valid update"))
        }
        self.library
            .apply_metadata(
                id,
                ApplyMetadataUpdate {
                    title: part(&update, "title"),
                    metadata: part(&update, "metadata"),
                    media: part(&update, "media"),
                    status: part(&update, "status"),
                },
                ApplyMetadataOptions {
                    overwrite: Some(overwrite),
                    ..Default::default()
                },
            )
            .expect("applied");
    }

    /// `library.updateGame(id, { user })`.
    #[track_caller]
    pub fn update_user(&self, id: &str, user: Value) {
        update_user(&self.library, id, user);
    }

    pub fn finished(&self) -> Vec<MetadataProgress> {
        let progress = self.progress.lock();
        progress
            .iter()
            .filter(|p| p.status != MetadataProgressStatus::Pending)
            .cloned()
            .collect()
    }

    pub fn progress_len(&self) -> usize {
        self.progress.lock().len()
    }

    #[track_caller]
    pub fn last_progress(&self) -> MetadataProgress {
        self.progress.lock().last().cloned().expect("a report")
    }

    pub fn clear_progress(&self) {
        self.progress.lock().clear();
    }

    pub async fn until(&self, predicate: impl Fn() -> bool) {
        self.until_within(5000, predicate).await;
    }

    pub async fn until_within(&self, timeout_ms: u64, predicate: impl Fn() -> bool) {
        let start = Instant::now();
        while !predicate() {
            assert!(
                start.elapsed() < Duration::from_millis(timeout_ms),
                "timed out; progress so far: {}",
                to_json(&*self.progress.lock())
            );
            sleep_ms(5).await;
        }
    }

    pub async fn until_finished(&self, count: usize) {
        self.until(|| self.finished().len() == count).await;
    }

    /// Resolves once both lanes drained (the `queued: 0` event).
    pub async fn until_drained(&self) {
        self.until(|| self.progress.lock().iter().any(|p| p.queued == Some(0)))
            .await;
    }
}

/// `library.updateGame(id, { user })`, for the hooks that hold the library alone.
#[track_caller]
pub fn update_user(library: &LibraryService, id: &str, user: Value) {
    let patch = serde_json::from_value(json!({ "user": user })).expect("a valid patch");
    library.update_game(id, patch, None).expect("updated");
}
