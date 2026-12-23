//! The PlayOut database (shared game_database) in the main process:
//!
//! - Reading: the shards the library's games live in are downloaded from the raw CDN (no account; If-None-Match with
//!   each shard's cached ETag) at start and every 6 hours, kept in userData/game-database/shards and in memory. A
//!   shard younger than 6 hours is not asked again; a 404 is an empty shard (the database branch may not exist yet); a
//!   failed download keeps the cached copy. The metadata service looks a game up before its scrapers run
//!   (lookup / lookup_cached). Downloading never re-applies rows to games already done: a matched game only gets the
//!   database's facts through the Refresh metadata button.
//! - Contributing: a game the database lacked is queued after a successful scrape (note_scraped). Ten minutes after
//!   the last game queued, and hourly, the queue is flushed through the relay's /contribute in batches: each row is
//!   built then from the stored record (the scraped values, never the user's or the cloud's edits), sent with the
//!   install's anonymous id. Every key the relay answers for (added, already present or refused) is remembered in
//!   sent.json and never sent again; the rows it added are put into the local shard copy, so they are found before
//!   the CDN has them.
//!
//! Port of `src/main/game-database/service.ts`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use bytes::Bytes;
use futures::future::{join_all, BoxFuture, Shared};
use futures::stream::{self, BoxStream};
use futures::{FutureExt, StreamExt};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::game_database::{
    encode_game_db_csv, game_db_row_of, game_db_row_problem, game_db_shard_path, parse_game_db_csv,
    GameDbRow, GAME_DB_MAX_ROWS_PER_REQUEST, GAME_DB_RAW_BASE,
};
use playout_shared::metadata_edit::game_metadata_key;
use playout_shared::recomp_play::{recomp_added_id, recomp_only_key};
use playout_shared::types::{Game, Settings, SourceId};
use regex::Regex;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::files::{
    date_parse_ms, empty_index, empty_queue, empty_sent, enqueue_game, is_shard_path, iso_of_ms,
    normalize_index, normalize_queue, normalize_sent, trim_sent, IndexFile, QueueFile, QueuedGame,
    SentEntry, SentFile, SentResult, ShardEntry,
};
use crate::logger::Logger;
use crate::metadata_cloud::service::MetadataCloudService;
use crate::services::library_service::LibraryService;
use crate::store::json_store::{JsonStore, JsonStoreOptions};
use crate::store::settings_store::SettingsStore;

/// A shard fetched this recently is not asked for again; also how often the library's shards are refreshed.
pub const SHARD_MAX_AGE_MS: i64 = 6 * 60 * 60 * 1000;
/// A shard whose download failed is not tried again before this.
pub const SHARD_RETRY_MS: i64 = 15 * 60 * 1000;
pub const SHARD_TIMEOUT_MS: u64 = 30_000;
/// A bigger shard is refused (a shard holds a few hundred rows: well under 1 MB).
pub const MAX_SHARD_BYTES: usize = 8 * 1024 * 1024;
/// Shards downloaded at once by the prefetch.
pub const PREFETCH_CONCURRENCY: usize = 4;
/// How long a lookup waits for its shard's download before it answers from what is cached.
pub const LOOKUP_TIMEOUT_MS: u64 = 5_000;
/// The queue is flushed this long after the last game was queued.
pub const FLUSH_DELAY_MS: i64 = 10 * 60 * 1000;
pub const FLUSH_INTERVAL_MS: i64 = 60 * 60 * 1000;
/// The first flush after start (the metadata cloud has read its install id and relay by then).
pub const FIRST_FLUSH_DELAY_MS: i64 = 2 * 60 * 1000;
/// A flush that stopped on a failure waits this long before the next (doubling up to FLUSH_BACKOFF_MAX_MS).
pub const FLUSH_RETRY_MS: i64 = 5 * 60 * 1000;
pub const FLUSH_BACKOFF_MAX_MS: i64 = 6 * 60 * 60 * 1000;
pub const CONTRIBUTE_TIMEOUT_MS: u64 = 30_000;

/// The part of LibraryService the database uses.
pub trait GameDatabaseLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
}

impl GameDatabaseLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
}

/// The settings as the database reads them (TS `{ get(): Settings }`): the settings store, or a test's own.
pub trait GameDatabaseSettingsSource: Send + Sync {
    fn get(&self) -> Settings;
}

impl GameDatabaseSettingsSource for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

/// Where contributions go: the metadata cloud's relay and install id (MetadataCloudService).
pub trait GameDatabaseRelay: Send + Sync {
    fn relay_endpoint(&self) -> String;
    fn install_id(&self) -> String;
}

impl GameDatabaseRelay for MetadataCloudService {
    fn relay_endpoint(&self) -> String {
        MetadataCloudService::relay_endpoint(self)
    }

    fn install_id(&self) -> String {
        MetadataCloudService::install_id(self)
    }
}

/// What the database asks of [`GameDbFetch`] (`fetch(url, { method, headers, body })`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameDbRequest {
    pub url: String,
    /// "GET" or "POST".
    pub method: &'static str,
    /// Header names as written ('User-Agent', 'If-None-Match').
    pub headers: IndexMap<String, String>,
    pub body: Option<String>,
}

/// The answer to a [`GameDbRequest`] (the parts of a Fetch `Response` the database reads).
pub struct GameDbResponse {
    pub status: u16,
    /// Header names in lower case.
    pub headers: IndexMap<String, String>,
    /// `response.body`; None when there is none.
    pub body: Option<BoxStream<'static, anyhow::Result<Bytes>>>,
}

impl GameDbResponse {
    /// An answer whose whole body is at hand (tests).
    pub fn new(status: u16, body: impl Into<Bytes>) -> Self {
        let body: Bytes = body.into();
        GameDbResponse {
            status,
            headers: IndexMap::new(),
            body: Some(stream::once(async move { Ok(body) }).boxed()),
        }
    }

    /// An answer without a body (a 304).
    pub fn empty(status: u16) -> Self {
        GameDbResponse {
            status,
            headers: IndexMap::new(),
            body: None,
        }
    }

    /// The same answer with one more header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .insert(name.to_ascii_lowercase(), value.to_string());
        self
    }

    /// `response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// `response.headers.get(name)`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// The whole body (`response.arrayBuffer()`).
    async fn bytes(&mut self) -> anyhow::Result<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        if let Some(mut body) = self.body.take() {
            while let Some(chunk) = body.next().await {
                out.extend_from_slice(&chunk?);
            }
        }
        Ok(out)
    }
}

/// The HTTP seam (`typeof fetch`). A call is cancelled by dropping its future.
pub type GameDbFetch =
    Arc<dyn Fn(GameDbRequest) -> BoxFuture<'static, anyhow::Result<GameDbResponse>> + Send + Sync>;

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        // Node's fetch uses no proxy, whatever HTTP_PROXY / HTTPS_PROXY say.
        .no_proxy()
        // As fetch: up to 20 redirects are followed.
        .redirect(reqwest::redirect::Policy::limited(20))
        .build()
        .unwrap_or_default()
});

/// The real thing: one request through `reqwest`.
fn default_fetch(request: GameDbRequest) -> BoxFuture<'static, anyhow::Result<GameDbResponse>> {
    async move {
        let mut builder = if request.method == "POST" {
            CLIENT.post(&request.url)
        } else {
            CLIENT.get(&request.url)
        };
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().await?;
        let status = response.status().as_u16();
        let mut headers: IndexMap<String, String> = IndexMap::new();
        for (name, value) in response.headers() {
            let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
            // A header sent twice reads as its values joined, as in the Fetch API.
            match headers.get_mut(name.as_str()) {
                Some(existing) => {
                    existing.push_str(", ");
                    existing.push_str(&value);
                }
                None => {
                    headers.insert(name.as_str().to_string(), value);
                }
            }
        }
        let body = response
            .bytes_stream()
            .map(|chunk| chunk.map_err(anyhow::Error::from))
            .boxed();
        Ok(GameDbResponse {
            status,
            headers,
            body: Some(body),
        })
    }
    .boxed()
}

/// `AbortSignal.timeout(ms)` over one step of a request: the step's result, or the timeout's error at `deadline`.
async fn within<T>(
    deadline: Instant,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("The operation was aborted due to timeout")),
    }
}

/// The response's text, or None when it is larger than `max_bytes`. The body is read in pieces and the download is
/// cancelled at the limit: a body sent without Content-Length (chunked, compressed) is never held in memory whole
/// just to be refused.
///
/// PORT-NOTE: the original imported this from metadata-cloud/service.ts, where it reads a Fetch `Response`. This
/// module has its own HTTP seam ([`GameDbResponse`]), so the same few lines live here over that type.
async fn read_text_within(
    res: &mut GameDbResponse,
    max_bytes: usize,
) -> anyhow::Result<Option<String>> {
    let mut bytes: Vec<u8> = Vec::new();
    if let Some(mut body) = res.body.take() {
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            if bytes.len() + chunk.len() > max_bytes {
                // Dropping the stream cancels the download.
                return Ok(None);
            }
            bytes.extend_from_slice(&chunk);
        }
    }
    Ok(Some(decode_text(&bytes)))
}

/// `new TextDecoder().decode(..)`, and what `response.text()` and `response.json()` read: bad sequences become
/// U+FFFD, a leading byte order mark is left out.
fn decode_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_string()
}

pub struct GameDatabaseDeps {
    /// userData/game-database
    pub dir: PathBuf,
    pub library: Arc<dyn GameDatabaseLibrary>,
    pub settings: Arc<dyn GameDatabaseSettingsSource>,
    pub relay: Arc<dyn GameDatabaseRelay>,
    pub app_version: String,
    pub log: Logger,
    /// Default: `reqwest`.
    pub fetch: Option<GameDbFetch>,
    /// Default: the clock (epoch milliseconds).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// The raw base URL of the shards (tests).
    pub raw_base: Option<String>,
    /// Store write debounce (tests use 0).
    pub debounce_ms: Option<u64>,
    /// How long a lookup waits for a download (tests shorten it).
    pub lookup_timeout_ms: Option<u64>,
}

/// A row found for a game, and whether it was found by the game's own key or by its Steam app (an alias).
#[derive(Debug, Clone, PartialEq)]
pub struct GameDbMatch {
    pub row: GameDbRow,
    pub key: String,
    pub alias: bool,
}

/// What the metadata service uses (scrapers/metadata_service.rs).
#[async_trait]
pub trait GameDatabaseLookup: Send + Sync {
    async fn lookup(&self, game: &Game) -> Option<GameDbMatch>;
    fn lookup_cached(&self, game: &Game) -> Option<GameDbMatch>;
    /// Download the shards these games' rows can be in (never fails).
    async fn prefetch_games(&self, games: &[Game]);
    fn note_scraped(&self, game_id: &str);
}

/// JavaScript's whitespace as `String.prototype.trim` and `Number()` take it off (not Rust's: U+FEFF is, U+0085 is
/// not).
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{FEFF}')
}

static DECIMAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[+-]?(?:[0-9]+\.?[0-9]*(?:[eE][+-]?[0-9]+)?|\.[0-9]+(?:[eE][+-]?[0-9]+)?)$")
        .expect("static regex")
});

/// JavaScript's `Number(text)`: NaN for what is not a number literal, 0 for blank text.
fn js_number(text: &str) -> f64 {
    let text = js_trim(text);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefixes, radix) in [(["0x", "0X"], 16), (["0o", "0O"], 8), (["0b", "0B"], 2)] {
        for prefix in prefixes {
            if let Some(digits) = text.strip_prefix(prefix) {
                if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                    return f64::NAN;
                }
                return digits.chars().fold(0.0, |n, c| {
                    n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
                });
            }
        }
    }
    if !DECIMAL_RE.is_match(text) {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// A Retry-After header (seconds or an HTTP date) in ms; None when absent or unreadable.
fn retry_after_ms(res: &GameDbResponse, now: i64) -> Option<i64> {
    let value = res.header("retry-after").filter(|v| !v.is_empty())?;
    let seconds = js_number(value);
    if seconds.is_finite() && seconds >= 0.0 {
        return Some((seconds * 1000.0) as i64);
    }
    date_parse_ms(value).map(|at| (at - now).max(0))
}

/// 2 ** 31: a Steam app id is below it.
const APP_ID_END: u64 = 1 << 31;

/// `numericAppId` of a number.
fn app_id_of_number(n: i64) -> Option<i64> {
    (n > 0 && (n as u64) < APP_ID_END).then_some(n)
}

/// `numericAppId` of text: digits alone (spaces around them allowed), above 0 and below 2 ** 31.
fn app_id_of_text(text: &str) -> Option<i64> {
    let text = js_trim(text);
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // More digits than a u64 holds is far above 2 ** 31 as well.
    let n = text.parse::<u64>().ok()?;
    (n > 0 && n < APP_ID_END).then_some(n as i64)
}

/// `numericAppId` of a provider extra: a number or text.
fn app_id_of_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::String(text) => app_id_of_text(text),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => app_id_of_number(i),
            // Above i64: no app id.
            (None, Some(_), _) => None,
            // A fraction's text has a point in it: not digits alone.
            (None, None, Some(f)) if f.fract() == 0.0 && f > 0.0 && f < APP_ID_END as f64 => {
                Some(f as i64)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The Steam app a non-Steam PC game's facts can be found by (its store link, else the app the Steam tags or a
/// scraper matched it to); None for a Steam game, a ROM and a game with none.
pub fn steam_alias_of(game: &Game) -> Option<i64> {
    if game.source == SourceId::Steam || game.source == SourceId::Rom {
        return None;
    }
    app_id_of_value(
        game.extra
            .as_ref()
            .and_then(|extra| extra.get("steamAppId")),
    )
    .or_else(|| {
        game.metadata
            .steam_tags
            .as_ref()
            .and_then(|tags| tags.app_id)
            .and_then(app_id_of_number)
    })
    .or_else(|| {
        game.metadata
            .sources
            .as_ref()
            .and_then(|sources| sources.get("steam"))
            .and_then(|id| app_id_of_text(id))
    })
}

/// Whether a game is one the database can take from this PC (whatever the database already has).
pub fn contributable(game: &Game) -> bool {
    if game.remote.is_some() {
        return false;
    }
    if game.source == SourceId::Manual {
        return false;
    }
    // A recompilation's own card or one added from the recompilations browser is not a game file of its system.
    if recomp_only_key(game).is_some_and(|key| !key.is_empty())
        || recomp_added_id(game).is_some_and(|id| !id.is_empty())
    {
        return false;
    }
    if game.source == SourceId::Rom && game.external_id.starts_with("Recompilations/") {
        return false;
    }
    game_db_row_of(game).is_some()
}

/// A row as `JSON.stringify` writes it: a whole number without a fraction (`620`, not `620.0`).
fn row_json(row: &GameDbRow) -> Value {
    let mut value = serde_json::to_value(row).unwrap_or(Value::Null);
    if let Some(fields) = value.as_object_mut() {
        for field in fields.values_mut() {
            let whole = match field {
                Value::Number(n) if n.is_f64() => n
                    .as_f64()
                    .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
                    .map(|f| f as i64),
                _ => None,
            };
            if let Some(whole) = whole {
                *field = Value::from(whole);
            }
        }
    }
    value
}

/// The first `max` UTF-16 units of `text` (`text.slice(0, max)`).
fn utf16_prefix(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// A background task others can wait for (a promise kept in a field: it runs whether or not anyone awaits it).
type SharedTask = Shared<BoxFuture<'static, ()>>;

fn shared_task(handle: JoinHandle<()>) -> SharedTask {
    async move {
        let _ = handle.await;
    }
    .boxed()
    .shared()
}

/// Runs `on_drop` when the task holding it ends, however it ends (`.finally(..)`).
struct Finally<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for Finally<F> {
    fn drop(&mut self) {
        if let Some(on_drop) = self.0.take() {
            on_drop();
        }
    }
}

type Shard = IndexMap<String, GameDbRow>;

#[derive(Default)]
struct State {
    /// Parsed shards by path (only those read from disk or downloaded).
    shards: HashMap<String, Shard>,
    /// Downloads in flight by path.
    inflight: HashMap<String, SharedTask>,
    /// When a shard's download last failed (not tried again for SHARD_RETRY_MS).
    failed_at: HashMap<String, i64>,
    prefetching: Option<SharedTask>,
    flushing: Option<SharedTask>,
    prefetch_timer: Option<JoinHandle<()>>,
    flush_interval: Option<JoinHandle<()>>,
    flush_timer: Option<JoinHandle<()>>,
    flush_not_before: i64,
    flush_failures: u32,
}

struct Inner {
    deps: GameDatabaseDeps,
    index: JsonStore<IndexFile>,
    queue: JsonStore<QueueFile>,
    sent: JsonStore<SentFile>,
    do_fetch: GameDbFetch,
    state: Mutex<State>,
    loaded: tokio::sync::OnceCell<()>,
    disposed: AtomicBool,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        for timer in [
            state.prefetch_timer.take(),
            state.flush_interval.take(),
            state.flush_timer.take(),
        ]
        .into_iter()
        .flatten()
        {
            timer.abort();
        }
    }
}

// PORT-NOTE: a handle to shared state (cloning it gives the same service), so the background downloads, the flush
// and the timers can hold it; the timers hold it weakly and end with the service.
#[derive(Clone)]
pub struct GameDatabaseService {
    inner: Arc<Inner>,
}

impl GameDatabaseService {
    pub fn new(deps: GameDatabaseDeps) -> Self {
        let debounce_ms = deps.debounce_ms.unwrap_or(400);
        // Machine-read files (the sent list grows with the library): written without indentation.
        let index = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("index.json"), empty_index)
                .normalize(|raw| normalize_index(&raw))
                .debounce_ms(debounce_ms)
                .compact(true),
        );
        let queue = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("queue.json"), empty_queue)
                .normalize(|raw| normalize_queue(&raw))
                .debounce_ms(debounce_ms)
                .compact(true),
        );
        let sent = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("sent.json"), empty_sent)
                .normalize(|raw| normalize_sent(&raw))
                .debounce_ms(debounce_ms)
                .compact(true),
        );
        let do_fetch: GameDbFetch = deps
            .fetch
            .clone()
            .unwrap_or_else(|| Arc::new(default_fetch));
        GameDatabaseService {
            inner: Arc::new(Inner {
                deps,
                index,
                queue,
                sent,
                do_fetch,
                state: Mutex::new(State::default()),
                loaded: tokio::sync::OnceCell::new(),
                disposed: AtomicBool::new(false),
            }),
        }
    }

    fn now(&self) -> i64 {
        match &self.inner.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    fn log(&self) -> &Logger {
        &self.inner.deps.log
    }

    fn disposed(&self) -> bool {
        self.inner.disposed.load(Ordering::SeqCst)
    }

    fn enabled(&self) -> bool {
        self.inner
            .deps
            .settings
            .get()
            .scrapers
            .game_database
            .enabled
    }

    fn contributing(&self) -> bool {
        let s = self.inner.deps.settings.get().scrapers.game_database;
        s.enabled && s.contribute
    }

    /// Read the files and the cached shards (once).
    ///
    /// PORT-NOTE: a read that failed is tried again by the next call (the original kept the rejected promise, so
    /// nothing worked until a restart).
    pub async fn load(&self) -> anyhow::Result<()> {
        self.inner
            .loaded
            .get_or_try_init(|| async {
                let (index, queue, sent) = tokio::join!(
                    self.inner.index.load(),
                    self.inner.queue.load(),
                    self.inner.sent.load()
                );
                index?;
                queue?;
                sent?;
                let paths: Vec<String> = self
                    .inner
                    .index
                    .read(|d| d.shards.keys().cloned().collect());
                for path in paths {
                    self.read_cached_shard(&path).await;
                }
                Ok::<(), anyhow::Error>(())
            })
            .await
            .map(|_| ())
    }

    /// Read the files, download the library's shards (then every 6 hours) and start the contribution timers.
    pub async fn start(&self) -> anyhow::Result<()> {
        self.load().await?;
        if self.disposed() {
            return Ok(());
        }
        let _ = self.start_prefetch();
        let weak = Arc::downgrade(&self.inner);
        let prefetch_timer = tokio::spawn(every(weak.clone(), SHARD_MAX_AGE_MS, |service| {
            let _ = service.start_prefetch();
        }));
        let flush_interval = tokio::spawn(every(weak, FLUSH_INTERVAL_MS, |service| {
            let _ = service.start_flush();
        }));
        {
            let mut state = self.inner.state.lock();
            if let Some(old) = state.prefetch_timer.replace(prefetch_timer) {
                old.abort();
            }
            if let Some(old) = state.flush_interval.replace(flush_interval) {
                old.abort();
            }
        }
        self.schedule_flush(FIRST_FLUSH_DELAY_MS);
        Ok(())
    }

    pub async fn dispose(&self) {
        self.inner.disposed.store(true, Ordering::SeqCst);
        {
            let mut state = self.inner.state.lock();
            for timer in [
                state.prefetch_timer.take(),
                state.flush_interval.take(),
                state.flush_timer.take(),
            ]
            .into_iter()
            .flatten()
            {
                timer.abort();
            }
        }
        tokio::join!(
            self.inner.index.flush(),
            self.inner.queue.flush(),
            self.inner.sent.flush()
        );
    }

    // --- shards -------------------------------------------------------------------------------------

    fn shard_file(&self, path: &str) -> PathBuf {
        let mut file = self.inner.deps.dir.join("shards");
        for part in path.split('/') {
            file.push(part);
        }
        file
    }

    async fn read_cached_shard(&self, path: &str) {
        if self.inner.state.lock().shards.contains_key(path) || !is_shard_path(path) {
            return;
        }
        let shard = match tokio::fs::read(self.shard_file(path)).await {
            Ok(bytes) => parse_game_db_csv(&String::from_utf8_lossy(&bytes)),
            // No copy (a 404 shard, or the file is gone): an empty shard until it is downloaded.
            Err(_) => Shard::new(),
        };
        self.inner
            .state
            .lock()
            .shards
            .insert(path.to_string(), shard);
    }

    async fn write_cached_shard(&self, path: &str, text: &str) -> anyhow::Result<()> {
        let file = self.shard_file(path);
        if let Some(parent) = file.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut tmp = file.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        tokio::fs::write(&tmp, text.as_bytes()).await?;
        tokio::fs::rename(&tmp, &file).await?;
        Ok(())
    }

    fn fresh(&self, path: &str) -> bool {
        let Some(fetched_at) = self
            .inner
            .index
            .read(|d| d.shards.get(path).map(|entry| entry.fetched_at.clone()))
        else {
            return false;
        };
        if !self.inner.state.lock().shards.contains_key(path) {
            return false;
        }
        let Some(at) = date_parse_ms(&fetched_at) else {
            return false;
        };
        let age = self.now() - at;
        (0..SHARD_MAX_AGE_MS).contains(&age)
    }

    /// Download a shard unless it is fresh (or failed a short while ago); never fails.
    pub async fn ensure_shard(&self, path: &str) {
        if let Some(running) = self.start_shard(path) {
            running.await;
        }
    }

    /// The shard's download: the one in flight, or a new one; None when there is nothing to download.
    fn start_shard(&self, path: &str) -> Option<SharedTask> {
        if !is_shard_path(path) || self.fresh(path) {
            return None;
        }
        let now = self.now();
        let mut state = self.inner.state.lock();
        if let Some(failed) = state.failed_at.get(path) {
            if now - failed < SHARD_RETRY_MS {
                return None;
            }
        }
        if let Some(running) = state.inflight.get(path) {
            return Some(running.clone());
        }
        let service = self.clone();
        let owned = path.to_string();
        let handle = crate::main_process::spawn_awaited(async move {
            let done = Finally(Some({
                let service = service.clone();
                let path = owned.clone();
                move || {
                    service.inner.state.lock().inflight.remove(&path);
                }
            }));
            if let Err(err) = service.download(&owned).await {
                let at = service.now();
                service
                    .inner
                    .state
                    .lock()
                    .failed_at
                    .insert(owned.clone(), at);
                service.log().debug(format!(
                    "game database: {owned} could not be read ({err:#})"
                ));
            }
            drop(done);
        });
        let running = shared_task(handle);
        state.inflight.insert(path.to_string(), running.clone());
        Some(running)
    }

    async fn download(&self, path: &str) -> anyhow::Result<()> {
        self.load().await?;
        let entry: Option<ShardEntry> = self.inner.index.read(|d| d.shards.get(path).cloned());
        let mut headers: IndexMap<String, String> = IndexMap::new();
        headers.insert("User-Agent".to_string(), "PlayOut".to_string());
        headers.insert("Accept".to_string(), "text/csv, */*".to_string());
        let has_rows = self
            .inner
            .state
            .lock()
            .shards
            .get(path)
            .is_some_and(|shard| !shard.is_empty());
        if let Some(etag) = entry.and_then(|e| e.etag).filter(|etag| !etag.is_empty()) {
            if has_rows {
                headers.insert("If-None-Match".to_string(), etag);
            }
        }
        let base = self
            .inner
            .deps
            .raw_base
            .as_deref()
            .unwrap_or(GAME_DB_RAW_BASE);
        let deadline = Instant::now() + Duration::from_millis(SHARD_TIMEOUT_MS);
        let mut res = within(
            deadline,
            (self.inner.do_fetch)(GameDbRequest {
                url: format!("{base}{path}"),
                method: "GET",
                headers,
                body: None,
            }),
        )
        .await?;
        let at = iso_of_ms(self.now());
        if res.status == 304 {
            self.read_cached_shard(path).await;
            self.inner.index.mutate(|d| match d.shards.get_mut(path) {
                Some(entry) => entry.fetched_at = at,
                None => {
                    d.shards.insert(
                        path.to_string(),
                        ShardEntry {
                            fetched_at: at,
                            etag: None,
                        },
                    );
                }
            });
            self.inner.state.lock().failed_at.remove(path);
            return Ok(());
        }
        // 404: the shard (or the whole database branch) does not exist yet: an empty shard, not an error.
        if res.status == 404 {
            self.inner
                .state
                .lock()
                .shards
                .insert(path.to_string(), Shard::new());
            let _ = tokio::fs::remove_file(self.shard_file(path)).await;
            self.set_index_entry(path, at, None);
            self.inner.state.lock().failed_at.remove(path);
            return Ok(());
        }
        if !res.ok() {
            bail!("the database answered {}", res.status);
        }
        let declared = js_number(res.header("content-length").unwrap_or("0"));
        if declared > MAX_SHARD_BYTES as f64 {
            bail!("the shard is too large");
        }
        let Some(text) = within(deadline, read_text_within(&mut res, MAX_SHARD_BYTES)).await?
        else {
            bail!("the shard is too large");
        };
        let rows = parse_game_db_csv(&text);
        self.write_cached_shard(path, &text).await?;
        self.inner
            .state
            .lock()
            .shards
            .insert(path.to_string(), rows);
        let etag = res
            .header("etag")
            .filter(|etag| !etag.is_empty())
            .map(str::to_string);
        self.set_index_entry(path, at, etag);
        self.inner.state.lock().failed_at.remove(path);
        Ok(())
    }

    /// `d.shards[path] = { fetchedAt, etag? }` (a path already there keeps its place).
    fn set_index_entry(&self, path: &str, fetched_at: String, etag: Option<String>) {
        self.inner.index.mutate(|d| {
            d.shards
                .insert(path.to_string(), ShardEntry { fetched_at, etag });
        });
    }

    /// The shard paths a game's row can be in: its own key's, then its Steam alias's.
    fn paths_of(&self, game: &Game) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(key) = game_metadata_key(game).filter(|key| !key.is_empty()) {
            out.push(game_db_shard_path(&key));
        }
        if let Some(alias) = steam_alias_of(game) {
            out.push(game_db_shard_path(&format!("steam-{alias}")));
        }
        out
    }

    /// Download the shards of every game in the library (PREFETCH_CONCURRENCY at a time); one run at a time.
    pub async fn prefetch(&self) {
        if let Some(running) = self.start_prefetch() {
            running.await;
        }
    }

    /// The prefetch: the one running, or a new one; None when the database is off or the service disposed.
    fn start_prefetch(&self) -> Option<SharedTask> {
        if self.disposed() || !self.enabled() {
            return None;
        }
        let mut state = self.inner.state.lock();
        if let Some(running) = &state.prefetching {
            return Some(running.clone());
        }
        let service = self.clone();
        let handle = crate::main_process::spawn_awaited(async move {
            let done = Finally(Some({
                let service = service.clone();
                move || {
                    service.inner.state.lock().prefetching = None;
                }
            }));
            let games = service.inner.deps.library.games();
            let count = service.fetch_shards_of(&games).await;
            if count > 0 {
                service
                    .log()
                    .info(format!("game database: {count} shard(s) checked"));
            }
            drop(done);
        });
        let running = shared_task(handle);
        state.prefetching = Some(running.clone());
        Some(running)
    }

    /// Download the shards these games' rows can be in (new games of a scan), PREFETCH_CONCURRENCY at a time.
    pub async fn prefetch_games(&self, games: &[Game]) {
        if self.disposed() || !self.enabled() {
            return;
        }
        // "Never fails": a load that failed leaves the downloads to try it again.
        if let Err(err) = self.load().await {
            self.log()
                .debug(format!("game database: prefetch failed ({err:#})"));
            return;
        }
        self.fetch_shards_of(games).await;
    }

    async fn fetch_shards_of(&self, games: &[Game]) -> usize {
        let mut paths: IndexSet<String> = IndexSet::new();
        for game in games {
            if game.remote.is_some() {
                continue;
            }
            for path in self.paths_of(game) {
                paths.insert(path);
            }
        }
        let count = paths.len();
        stream::iter(paths)
            .for_each_concurrent(PREFETCH_CONCURRENCY, |path| async move {
                if !self.disposed() {
                    self.ensure_shard(&path).await;
                }
            })
            .await;
        count
    }

    // --- lookup -------------------------------------------------------------------------------------

    fn find(&self, game: &Game) -> Option<GameDbMatch> {
        if game.remote.is_some() {
            return None;
        }
        let state = self.inner.state.lock();
        if let Some(key) = game_metadata_key(game).filter(|key| !key.is_empty()) {
            let row = state
                .shards
                .get(&game_db_shard_path(&key))
                .and_then(|shard| shard.get(&key));
            if let Some(row) = row {
                return Some(GameDbMatch {
                    row: row.clone(),
                    key,
                    alias: false,
                });
            }
        }
        if let Some(alias) = steam_alias_of(game) {
            let alias_key = format!("steam-{alias}");
            let row = state
                .shards
                .get(&game_db_shard_path(&alias_key))
                .and_then(|shard| shard.get(&alias_key));
            if let Some(row) = row {
                return Some(GameDbMatch {
                    row: row.clone(),
                    key: alias_key,
                    alias: true,
                });
            }
        }
        None
    }

    /// The game's row from what is in memory (no download): by its key, else by its Steam app.
    pub fn lookup_cached(&self, game: &Game) -> Option<GameDbMatch> {
        self.find(game)
    }

    /// The game's row, downloading its shards when they are missing or stale (waiting at most LOOKUP_TIMEOUT_MS,
    /// then answering from what is cached). Never fails.
    pub async fn lookup(&self, game: &Game) -> Option<GameDbMatch> {
        if game.remote.is_some() {
            return None;
        }
        match self.load().await {
            Ok(()) => {
                let paths = self.paths_of(game);
                if !paths.is_empty() {
                    let wait = Duration::from_millis(
                        self.inner
                            .deps
                            .lookup_timeout_ms
                            .unwrap_or(LOOKUP_TIMEOUT_MS),
                    );
                    // The downloads go on after the wait is over: they run as tasks of their own.
                    let _ = tokio::time::timeout(
                        wait,
                        join_all(paths.iter().map(|path| self.ensure_shard(path))),
                    )
                    .await;
                }
            }
            Err(err) => self
                .log()
                .debug(format!("game database: lookup failed ({err:#})")),
        }
        self.find(game)
    }

    // --- contributions ------------------------------------------------------------------------------

    /// Keys sent or found present already (tests and status).
    pub fn sent_result(&self, key: &str) -> Option<SentResult> {
        self.inner
            .sent
            .read(|s| s.keys.get(key).map(|entry| entry.result))
    }

    /// Games waiting to be contributed (tests and status).
    pub fn queued(&self) -> Vec<String> {
        self.inner
            .queue
            .read(|q| q.items.iter().map(|i| i.key.clone()).collect())
    }

    fn was_sent(&self, key: &str) -> bool {
        self.inner.sent.read(|s| s.keys.contains_key(key))
    }

    /// Whether the shard the key belongs to has it (in memory).
    fn in_shard(&self, key: &str) -> bool {
        self.inner
            .state
            .lock()
            .shards
            .get(&game_db_shard_path(key))
            .is_some_and(|shard| shard.contains_key(key))
    }

    /// After a successful scrape (or a match the user picked) of a game the database lacked: queue it to be
    /// contributed. Nothing happens for a game the database has, that was contributed before, or that is not one it
    /// takes.
    pub fn note_scraped(&self, game_id: &str) {
        if self.disposed() || !self.contributing() {
            return;
        }
        let Some(game) = self.inner.deps.library.get_game(game_id) else {
            return;
        };
        if !contributable(&game) {
            return;
        }
        let Some(key) = game_metadata_key(&game).filter(|key| !key.is_empty()) else {
            return;
        };
        if self.was_sent(&key) || self.in_shard(&key) {
            return;
        }
        let queued_at = iso_of_ms(self.now());
        let next = QueuedGame {
            game_id: game_id.to_string(),
            key,
            queued_at,
        };
        self.inner
            .queue
            .mutate(|q| q.items = enqueue_game(&q.items, next));
        self.schedule_flush(FLUSH_DELAY_MS);
    }

    fn schedule_flush(&self, delay_ms: i64) {
        if self.disposed() {
            return;
        }
        // PORT-NOTE: a timer needs the runtime; outside one (no caller in the app is) the hourly flush sends the
        // queue instead.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let now = self.now();
        let weak = Arc::downgrade(&self.inner);
        let mut state = self.inner.state.lock();
        if let Some(timer) = state.flush_timer.take() {
            timer.abort();
        }
        let wait = delay_ms.max(state.flush_not_before - now).max(0) as u64;
        state.flush_timer = Some(runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let service = GameDatabaseService { inner };
            // No longer the pending timer: a flush that schedules the next one must not cancel this task.
            service.inner.state.lock().flush_timer = None;
            let _ = service.start_flush();
        }));
    }

    fn mark_sent(&self, keys: &[String], result: SentResult) {
        if keys.is_empty() {
            return;
        }
        let at = iso_of_ms(self.now());
        self.inner.sent.mutate(|s| {
            for key in keys {
                s.keys.insert(
                    key.clone(),
                    SentEntry {
                        at: at.clone(),
                        result,
                    },
                );
            }
            s.keys = trim_sent(std::mem::take(&mut s.keys));
        });
    }

    fn dequeue(&self, keys: &[String]) {
        let drop: HashSet<&str> = keys.iter().map(String::as_str).collect();
        if drop.is_empty() {
            return;
        }
        self.inner
            .queue
            .mutate(|q| q.items.retain(|i| !drop.contains(i.key.as_str())));
    }

    /// A failed or limited flush: wait (the relay's Retry-After, else doubling) and flush again then.
    fn back_off(&self, retry_after: Option<i64>) {
        let now = self.now();
        let wait = {
            let mut state = self.inner.state.lock();
            let wait = match retry_after {
                Some(retry_after) => retry_after.saturating_add(30_000),
                None => {
                    state.flush_failures = state.flush_failures.saturating_add(1);
                    let doubled =
                        FLUSH_RETRY_MS as f64 * 2f64.powf(f64::from(state.flush_failures - 1));
                    (FLUSH_BACKOFF_MAX_MS as f64).min(doubled) as i64
                }
            };
            state.flush_not_before = now.saturating_add(wait);
            wait
        };
        self.schedule_flush(wait);
    }

    /// Send the waiting games through the relay's /contribute (one flush at a time).
    pub async fn flush(&self) {
        self.start_flush().await;
    }

    /// The flush: the one running, or a new one.
    fn start_flush(&self) -> SharedTask {
        let mut state = self.inner.state.lock();
        if let Some(running) = &state.flushing {
            return running.clone();
        }
        let service = self.clone();
        let handle = crate::main_process::spawn_awaited(async move {
            let done = Finally(Some({
                let service = service.clone();
                move || {
                    service.inner.state.lock().flushing = None;
                }
            }));
            if let Err(err) = service.run_flush().await {
                service
                    .log()
                    .warn(format!("game database: contributing failed ({err:#})"));
            }
            drop(done);
        });
        let running = shared_task(handle);
        state.flushing = Some(running.clone());
        running
    }

    async fn run_flush(&self) -> anyhow::Result<()> {
        self.load().await?;
        let not_before = self.inner.state.lock().flush_not_before;
        if self.disposed() || !self.contributing() || self.now() < not_before {
            return Ok(());
        }
        let relay = self.inner.deps.relay.relay_endpoint();
        let relay = relay.trim_end_matches('/');
        let client_id = self.inner.deps.relay.install_id();
        let items: Vec<QueuedGame> = self.inner.queue.read(|q| q.items.clone());
        // No relay known yet (the metadata cloud announces it): the games wait for the next flush.
        if relay.is_empty() || items.is_empty() {
            return Ok(());
        }
        // The rows are built now, from the stored records: what the scrapers found, never an edit.
        let mut rows: Vec<GameDbRow> = Vec::new();
        let mut gone: Vec<String> = Vec::new();
        let mut present: Vec<String> = Vec::new();
        for item in &items {
            let row = self
                .inner
                .deps
                .library
                .get_game(&item.game_id)
                .filter(contributable)
                .and_then(|game| game_db_row_of(&game))
                .filter(|row| row.key == item.key && !self.was_sent(&item.key));
            match row {
                None => gone.push(item.key.clone()),
                Some(row) if self.in_shard(&row.key) => present.push(row.key),
                Some(row) => rows.push(row),
            }
        }
        self.mark_sent(&present, SentResult::Present);
        gone.extend(present);
        self.dequeue(&gone);
        let url = format!("{relay}/contribute");
        for batch in rows.chunks(GAME_DB_MAX_ROWS_PER_REQUEST) {
            if self.disposed() {
                break;
            }
            if !self.contributing() {
                return Ok(());
            }
            if !self.send(&url, &client_id, batch).await {
                return Ok(());
            }
        }
        Ok(())
    }

    /// One batch; false when the flush stops here (it backed off).
    async fn send(&self, url: &str, client_id: &str, batch: &[GameDbRow]) -> bool {
        let keys: Vec<String> = batch.iter().map(|r| r.key.clone()).collect();
        let body = json!({
            "clientId": client_id,
            "appVersion": self.inner.deps.app_version,
            "rows": batch.iter().map(row_json).collect::<Vec<Value>>(),
        })
        .to_string();
        let mut headers: IndexMap<String, String> = IndexMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers.insert("User-Agent".to_string(), "PlayOut".to_string());
        let deadline = Instant::now() + Duration::from_millis(CONTRIBUTE_TIMEOUT_MS);
        let sent = within(
            deadline,
            (self.inner.do_fetch)(GameDbRequest {
                url: url.to_string(),
                method: "POST",
                headers,
                body: Some(body),
            }),
        )
        .await;
        let mut res = match sent {
            Ok(res) => res,
            Err(err) => {
                self.log().debug(format!(
                    "game database: the relay could not be reached ({err:#})"
                ));
                self.back_off(None);
                return false;
            }
        };
        if res.status == 429 {
            self.log()
                .info("game database: the relay limited contributions; waiting");
            self.back_off(retry_after_ms(&res, self.now()));
            return false;
        }
        // The relay will never take this batch as it is: it is not sent again.
        if res.status == 400 || res.status == 413 || res.status == 415 {
            let text = match within(deadline, res.bytes()).await {
                Ok(bytes) => decode_text(&bytes),
                Err(_) => String::new(),
            };
            self.log().warn(format!(
                "game database: the relay refused {} game(s): {}",
                keys.len(),
                utf16_prefix(&text, 300)
            ));
            self.mark_sent(&keys, SentResult::Refused);
            self.dequeue(&keys);
            return true;
        }
        if !res.ok() {
            self.log()
                .debug(format!("game database: the relay answered {}", res.status));
            self.back_off(retry_after_ms(&res, self.now()));
            return false;
        }
        let body: Value = match within(deadline, res.bytes())
            .await
            .and_then(|bytes| Ok(serde_json::from_str::<Value>(&decode_text(&bytes))?))
        {
            Ok(body) => body,
            Err(_) => {
                self.back_off(None);
                return false;
            }
        };
        let in_batch: HashSet<&str> = keys.iter().map(String::as_str).collect();
        let key_list = |value: Option<&Value>| -> Vec<String> {
            value
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .filter(|k| in_batch.contains(k))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        let added = key_list(body.get("added"));
        let present = key_list(body.get("present"));
        let refused: Vec<String> = body
            .get("refused")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|r| r.as_object().and_then(|r| r.get("key")))
                    .filter_map(Value::as_str)
                    .filter(|k| in_batch.contains(k))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if body.get("ok") != Some(&Value::Bool(true)) {
            self.back_off(None);
            return false;
        }
        self.inner.state.lock().flush_failures = 0;
        self.mark_sent(&added, SentResult::Added);
        self.mark_sent(&present, SentResult::Present);
        self.mark_sent(&refused, SentResult::Refused);
        // The games the relay left for a later request (its budget of GitHub calls ran out, or GitHub failed after
        // some were added) stay queued and are sent again by a later flush. Any other game it did not answer for
        // goes.
        let answered: HashSet<&str> = added
            .iter()
            .chain(&present)
            .chain(&refused)
            .map(String::as_str)
            .collect();
        let later: HashSet<String> = key_list(body.get("later"))
            .into_iter()
            .filter(|k| !answered.contains(k.as_str()))
            .collect();
        let leaving: Vec<String> = keys
            .iter()
            .filter(|k| !later.contains(*k))
            .cloned()
            .collect();
        self.dequeue(&leaving);
        self.keep_added(
            batch
                .iter()
                .filter(|r| added.contains(&r.key))
                .cloned()
                .collect(),
        )
        .await;
        if !added.is_empty() {
            self.log().info(format!(
                "game database: added {} game(s) to the PlayOut database",
                added.len()
            ));
        }
        if !later.is_empty() {
            self.schedule_flush(FLUSH_RETRY_MS);
            return false;
        }
        true
    }

    /// Put rows the relay added into the local shard copies, so this PC finds them before the raw CDN serves the
    /// new shard. The shard counts as freshly fetched (without an ETag: its next download is a whole one).
    async fn keep_added(&self, rows: Vec<GameDbRow>) {
        let mut by_path: IndexMap<String, Vec<GameDbRow>> = IndexMap::new();
        for row in rows {
            if game_db_row_problem(&row).is_some() {
                continue;
            }
            by_path
                .entry(game_db_shard_path(&row.key))
                .or_default()
                .push(row);
        }
        let at = iso_of_ms(self.now());
        for (path, list) in by_path {
            if !is_shard_path(&path) {
                continue;
            }
            self.read_cached_shard(&path).await;
            let all: Vec<GameDbRow> = {
                let mut state = self.inner.state.lock();
                let shard = state.shards.entry(path.clone()).or_default();
                for row in list {
                    if !shard.contains_key(&row.key) {
                        shard.insert(row.key.clone(), row);
                    }
                }
                shard.values().cloned().collect()
            };
            if let Err(err) = self
                .write_cached_shard(&path, &encode_game_db_csv(&all))
                .await
            {
                self.log().debug(format!(
                    "game database: {path} could not be saved ({err:#})"
                ));
            }
            self.set_index_entry(&path, at.clone(), None);
        }
    }
}

/// `setInterval(tick, ms)` for as long as the service lives.
async fn every(weak: Weak<Inner>, ms: i64, tick: impl Fn(&GameDatabaseService) + Send) {
    loop {
        tokio::time::sleep(Duration::from_millis(ms.max(0) as u64)).await;
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let service = GameDatabaseService { inner };
        if service.disposed() {
            return;
        }
        tick(&service);
    }
}

#[async_trait]
impl GameDatabaseLookup for GameDatabaseService {
    async fn lookup(&self, game: &Game) -> Option<GameDbMatch> {
        GameDatabaseService::lookup(self, game).await
    }

    fn lookup_cached(&self, game: &Game) -> Option<GameDbMatch> {
        GameDatabaseService::lookup_cached(self, game)
    }

    async fn prefetch_games(&self, games: &[Game]) {
        GameDatabaseService::prefetch_games(self, games).await
    }

    fn note_scraped(&self, game_id: &str) {
        GameDatabaseService::note_scraped(self, game_id)
    }
}
