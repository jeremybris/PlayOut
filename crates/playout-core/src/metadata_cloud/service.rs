//! The PlayOut metadata cloud (playout_shared::metadata_cloud) in the main process:
//!
//! - Sync: downloads the repository's all.json (no account; If-None-Match with the cached ETag) at start and every 6
//!   hours, retrying sooner after a failure, caches it in userData/metadata-cloud/cache.json and lays it over the
//!   library through the MetadataCloudOverlay (games added later pick their entry up by key on their own).
//! - Owner: with a fine-grained token that may write to the repository, a saved edit is published at once
//!   (games/<key>.json through the Contents API, merged onto the fields already there; the repository's Action then
//!   rebuilds all.json) and the open suggestions can be approved (merged) or rejected (closed).
//! - Everyone else: a saved edit is suggested through the relay (metadata-relay/), which opens a pull request for the
//!   owner. Without a relay, or while it cannot be reached, the edit waits in queue.json and is retried hourly and at
//!   start (a flush stops at the first edit that cannot go and backs off: exactly the relay's Retry-After when it
//!   limited the suggestions, 30 per hour from one PC, else doubling; a timer flushes again when the wait is over).
//!   Waiting edits are never dropped for their age or their attempts; only the oldest go when more than MAX_QUEUED
//!   wait. Resetting a field takes it out of the game's waiting edit.
//! - The owner's own writes (publishes, approvals) are kept in the cache as pending until a downloaded all.json carries
//!   them, so an all.json built before them does not hide them; the owner's matching local edit is tidied away only
//!   then.
//! - Recompilations added in the Recompilations browser (recomp service add_recomp): the owner writes
//!   recomps/<owner>__<repo>.json on main (pending until all.json carries it), anyone else sends it to the relay's
//!   /suggest-recomp, which opens a pull request labelled 'recomp-suggestion'. They wait in queue.json's `recomps` list
//!   with the edits' backoff. all.json's `recomps` (PlayOut's list, read strictly) reaches the browser through
//!   cloud_recomps() and on_cloud_recomps().
//!
//! PORT-NOTE: JavaScript starts a promise's work when the function is called, whether or not anyone awaits it, and
//! one delivery follows another in the order the calls were made. The methods that relied on it (`sync`,
//! `flush_queue`, `on_edited`, `submit_recomp`) are therefore plain functions that do their synchronous part at once,
//! start the rest as a task and return a future of its result: dropping that future does not stop the work.
//!
//! The service's own methods are in two private submodules: `sync_impl` (status, all.json, the owner token) and
//! `delivery_impl` (edits, the queue, recompilations, suggestions).
use std::future::Future;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use base64::Engine;
use chrono::{Local, SecondsFormat, TimeZone, Utc};
use futures::future::{BoxFuture, Shared};
use futures::{FutureExt, StreamExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{MetadataSuggestionAction, Unsubscribe};
use playout_shared::i18n::{Translate, TranslateVars};
use playout_shared::metadata_cloud::{
    diff_metadata_fields, merge_metadata_fields, metadata_field_label, normalize_relay_url,
    queue_limit_text, relay_limit, same_metadata_value, unsafe_metadata_fields,
    MetadataCloudConfigPatch, MetadataCloudNotice, MetadataCloudNoticeKind, MetadataCloudStatus,
    MetadataCloudStatusToken, MetadataQueueLimit, MetadataSuggestion, MetadataTokenState,
    METADATA_ALL_JSON_URL, METADATA_REPO,
};
use playout_shared::metadata_edit::{
    game_metadata_key, local_metadata_edit, MetadataEdit, MetadataEditField, METADATA_EDIT_FIELDS,
};
use playout_shared::recomp::{AddedRecompState, CloudRecomp, RecompSendResult};
use playout_shared::translate_vars;
use playout_shared::types::{Game, PlayOutEvent};
use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::files::{
    default_config, empty_cache, empty_queue, enqueue_edit_reporting, normalize_cache,
    normalize_config, normalize_queue, parse_queued_recomp, prune_queued, CloudCacheFile,
    CloudConfigFile, CloudConfigToken, PendingRecomp, PendingWrite, QueueFile, QueuedEdit,
    QueuedRecomp, MAX_QUEUED,
};
use super::github::{
    default_fetch, Fetch, FetchRequest, FetchResponse, GitHubClient, GitHubClientOptions,
    GitHubError, PullRequestInfo, WriteFileOptions,
};
use super::recomps::{parse_cloud_recomps, recomp_file_path};
use crate::accounts::token_store::{SafeStorage, TokenCrypto};
use crate::events::EventBus;
use crate::game_database::files::date_parse_ms;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async, caught, spawn_awaited};
use crate::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use crate::metadata_edits::schema::{for_cloud, safe_parse_metadata_edit};
use crate::services::library_service::{LibraryService, MetadataEditChange, MetadataEditedHook};
use crate::store::json_store::{JsonStore, JsonStoreOptions};
use crate::util::text::{is_js_whitespace, js_trim};

mod delivery_impl;
mod sync_impl;

pub const SYNC_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
pub const QUEUE_INTERVAL_MS: i64 = 60 * 60 * 1000;
/// First retry after a failed download; doubles up to SYNC_INTERVAL_MS.
pub const SYNC_RETRY_MS: i64 = 5 * 60 * 1000;
/// A bigger all.json is refused (thousands of games fit in a few MB).
pub const MAX_ALL_JSON_BYTES: usize = 32 * 1024 * 1024;
/// The label the relay gives its pull requests.
pub const SUGGESTION_LABEL: &str = "suggestion";
/// all.json is checked again this soon after an owner write (longer than the raw CDN's ~5 minute cache).
pub const PENDING_RECHECK_MS: i64 = 6 * 60 * 1000;
/// An owner write all.json still does not carry after this long is no longer laid over it.
pub const PENDING_MAX_MS: i64 = 24 * 60 * 60 * 1000;
/// An all.json built this long after an owner write is taken as it is (clock differences stay within it).
pub const PENDING_BUILD_MARGIN_MS: i64 = 10 * 60 * 1000;
/// A flush that stopped on a failure waits this long before the next (doubling up to QUEUE_BACKOFF_MAX_MS).
pub const QUEUE_RETRY_MS: i64 = 5 * 60 * 1000;
pub const QUEUE_BACKOFF_MAX_MS: i64 = 6 * 60 * 60 * 1000;
/// Added to the relay's Retry-After when it limited the suggestions (429): its hour has surely turned by then, even
/// with the clocks a little apart. The limit is not a failure, so it never doubles.
pub const QUEUE_RATE_LIMIT_MARGIN_MS: i64 = 30 * 1000;

static GAME_FILE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^games/([^/]+)\.json$").expect("static regex"));

/// The part of LibraryService the cloud uses.
pub trait CloudLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn set_metadata_edited_hook(&self, hook: Option<MetadataEditedHook>);
    fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game>;
    /// The same tidy-up for the user's edits of host-only games (LibraryService::tidy_remote_metadata_edit): the edit
    /// stored under `key` drops the fields the cloud now carries with the same value. Optional in TS: nothing by
    /// default.
    fn tidy_remote_metadata_edit(&self, _key: &str, _fields: &MetadataEdit) -> anyhow::Result<()> {
        Ok(())
    }
}

impl CloudLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn set_metadata_edited_hook(&self, hook: Option<MetadataEditedHook>) {
        LibraryService::set_metadata_edited_hook(self, hook)
    }

    fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> anyhow::Result<Game> {
        LibraryService::clear_metadata_edit(self, id, fields)
    }

    fn tidy_remote_metadata_edit(&self, key: &str, fields: &MetadataEdit) -> anyhow::Result<()> {
        LibraryService::tidy_remote_metadata_edit(self, key, fields);
        Ok(())
    }
}

/// `deps.now`: the clock, in epoch milliseconds.
pub type CloudClock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct MetadataCloudDeps {
    /// userData/metadata-cloud
    pub dir: PathBuf,
    pub overlay: Arc<MetadataCloudOverlay>,
    pub library: Arc<dyn CloudLibrary>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    pub app_version: String,
    /// Default: `reqwest` (github::default_fetch).
    pub fetch: Option<Fetch>,
    /// safeStorage (injected in tests).
    pub crypto: Option<Arc<dyn TokenCrypto>>,
    pub now: Option<CloudClock>,
    /// all.json's URL (tests).
    pub all_json_url: Option<String>,
    /// Store write debounce (tests use 0).
    pub debounce_ms: Option<u64>,
}

/// Could not go now (no relay, unreachable, 429 / 5xx, token refused): it stays queued.
#[derive(Debug, Clone, Default, PartialEq)]
struct RetryDelivery {
    message: String,
    retry_after_ms: Option<i64>,
    /// A 429: the suggestion service limited this PC ('client') or everyone ('service').
    limit: Option<MetadataQueueLimit>,
    /// Not sent at all: the queue waits before sending again.
    waiting: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Delivery {
    Done { message: String },
    Unchanged { message: String },
    Retry(RetryDelivery),
    Drop { message: String },
}

/// How sending one added recompilation went.
#[derive(Debug, Clone, PartialEq)]
enum RecompDelivery {
    Published,
    /// PlayOut lists it already (the file is on main).
    Listed,
    Suggested {
        pr_url: Option<String>,
    },
    Retry(RetryDelivery),
    Drop {
        message: String,
    },
}

/// What `submit_recomp` is given: the repository and what the user says of it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubmitRecompOptions {
    pub id: String,
    pub repo: String,
    pub game: String,
    pub system_id: String,
    pub blurb: Option<String>,
}

/// Electron's `safeStorage`, as the accounts' token store uses it.
fn electron_crypto() -> Arc<dyn TokenCrypto> {
    Arc::new(SafeStorage::new(
        crate::host::host().user_data_dir().join("Local State"),
    ))
}

fn error_text(err: &anyhow::Error) -> String {
    err.to_string()
}

/// `err instanceof GitHubError ? err.status : 0`.
fn github_status(err: &anyhow::Error) -> i64 {
    err.downcast_ref::<GitHubError>()
        .map(|e| i64::from(e.status))
        .unwrap_or(0)
}

/// `tMain(key, vars)`.
fn t(key: &str, vars: TranslateVars) -> String {
    t_main(key, Some(&vars))
}

/// `tMain` as the translator the shared helpers take.
fn translate() -> Translate {
    Arc::new(|key, vars| t_main(key, vars))
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(date) => date.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => String::new(),
    }
}

/// `text.slice(0, max)`, counted in UTF-16 units as JS does.
fn utf16_prefix(text: &str, max: usize) -> String {
    if text.len() <= max {
        // Never more UTF-16 units than bytes.
        return text.to_string();
    }
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// `Buffer.from(text, 'base64')`: Node skips what is not base64 and does not ask for padding.
fn decode_base64(text: &str) -> Vec<u8> {
    let cleaned: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_'))
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    // A dangling single character carries no byte: Node drops it.
    let usable = if cleaned.len() % 4 == 1 {
        &cleaned[..cleaned.len() - 1]
    } else {
        &cleaned[..]
    };
    STANDARD_NO_PAD.decode(usable).unwrap_or_default()
}

/// JS `Number(text)` for a header's value: None where JS gives NaN.
fn js_number(text: &str) -> Option<f64> {
    let text = js_trim(text);
    if text.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = text.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix).ok().map(|n| n as f64);
        }
    }
    match text {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // Rust also reads "inf", "nan" and "infinity", which JS does not.
    if !text
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
    {
        return None;
    }
    text.parse::<f64>().ok()
}

/// `AbortSignal.timeout(ms)` over one step of a request: the step's result, or the timeout's error at `deadline`.
async fn within<T>(
    deadline: Instant,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    match tokio::time::timeout_at(deadline, work).await {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("The operation was aborted due to timeout")),
    }
}

/// A response's body as UTF-8 text, or None when it is longer than `max_bytes`. Counted in bytes as they arrive, and
/// the download is cancelled at the limit (the body's stream is dropped): a body sent without Content-Length
/// (chunked, compressed) is never held in memory whole just to be refused.
pub async fn read_text_within(
    res: &mut FetchResponse,
    max_bytes: usize,
) -> anyhow::Result<Option<String>> {
    let Some(mut body) = res.body.take() else {
        return Ok(Some(String::new()));
    };
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > max_bytes {
            drop(body);
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&bytes);
    // As TextDecoder: a byte order mark is not part of the text.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    Ok(Some(text.to_string()))
}

/// A games/<key>.json's fields (validated), title and key.
struct GameFile {
    fields: MetadataEdit,
    title: Option<String>,
    /// `raw.key` as the file has it (None: absent).
    key: Option<Value>,
}

/// None when it is not a usable game file.
fn parse_game_file(text: Option<&str>) -> Option<GameFile> {
    let text = text.filter(|text| !text.is_empty())?;
    let raw: Value = serde_json::from_str(text).ok()?;
    let raw = raw.as_object()?;
    let fields = safe_parse_metadata_edit(raw.get("fields").unwrap_or(&Value::Null))?;
    Some(GameFile {
        fields,
        title: raw
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .map(str::to_string),
        key: raw.get("key").cloned(),
    })
}

/// A Retry-After header (seconds or an HTTP date) in ms; None when absent or unreadable.
fn retry_after_ms(res: &FetchResponse, now: i64) -> Option<i64> {
    let value = res
        .header("retry-after")
        .filter(|value| !value.is_empty())?;
    if let Some(seconds) = js_number(value) {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some((seconds * 1000.0) as i64);
        }
    }
    date_parse_ms(value).map(|at| (at - now).max(0))
}

/// Whether every field `pending` sets has the same value in `there`.
fn carries(there: Option<&MetadataEdit>, pending: &MetadataEdit) -> bool {
    let Some(there) = there else {
        return false;
    };
    METADATA_EDIT_FIELDS.iter().copied().all(|f| {
        !pending.has(f) || same_metadata_value(pending.value(f).as_ref(), there.value(f).as_ref())
    })
}

/// What a suggestion changes against its base: the fields its head sets to another value, and the fields the base has
/// that its head no longer has (removed).
fn suggestion_delta(
    base: &MetadataEdit,
    head: &MetadataEdit,
) -> (MetadataEdit, Vec<MetadataEditField>) {
    let mut set = MetadataEdit::default();
    let mut removed: Vec<MetadataEditField> = Vec::new();
    for f in METADATA_EDIT_FIELDS.iter().copied() {
        if head.has(f) {
            if !same_metadata_value(base.value(f).as_ref(), head.value(f).as_ref()) {
                set.copy_field_from(head, f);
            }
        } else if base.has(f) {
            removed.push(f);
        }
    }
    (set, removed)
}

/// Only `fields` of `edit`.
fn pick(edit: &MetadataEdit, fields: &[MetadataEditField]) -> MetadataEdit {
    let mut out = MetadataEdit::default();
    for f in fields.iter().copied() {
        if edit.has(f) {
            out.copy_field_from(edit, f);
        }
    }
    out
}

/// The fields object a publish writes: `after`, except that a field this publish did not change keeps the file's own
/// JSON. Parts a newer PlayOut added (keys this build's schema strips, such as a later controls flag, or a whole field
/// it does not know) then survive an older build editing another field of the game. A known field that failed
/// validation is still left out.
///
/// PORT-NOTE: TS told "not changed" by object identity (the merge copies an untouched field as the same value). A
/// Rust value has no identity, so a field counts as unchanged when its value is the same before and after: a publish
/// that sets a field to the value it already has now keeps that field's own JSON too, instead of rewriting it without
/// the parts this build does not know.
pub fn keep_unknown_parts(
    raw: &Value,
    before: &MetadataEdit,
    after: &MetadataEdit,
) -> Map<String, Value> {
    let mut out: Map<String, Value> = Map::new();
    if let Some(raw) = raw.as_object() {
        for (name, value) in raw {
            match MetadataEditField::from_str(name) {
                Err(_) => {
                    out.insert(name.clone(), value.clone());
                }
                Ok(f) => {
                    let was = before.value(f);
                    if was.is_some() && was == after.value(f) {
                        out.insert(name.clone(), value.clone());
                    }
                }
            }
        }
    }
    for f in METADATA_EDIT_FIELDS.iter().copied() {
        if let Some(value) = after.value(f) {
            if !out.contains_key(f.as_str()) {
                out.insert(f.as_str().to_string(), value);
            }
        }
    }
    out
}

/// `title.replace(/^Suggestion:\s*/i, '')`.
fn without_suggestion_prefix(title: &str) -> String {
    const PREFIX: &str = "suggestion:";
    match title.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => title[PREFIX.len()..]
            .trim_start_matches(is_js_whitespace)
            .to_string(),
        _ => title.to_string(),
    }
}

/// `/^https:\/\/github\.com\/\S{1,300}$/`
fn is_github_url(url: &str) -> bool {
    match url.strip_prefix("https://github.com/") {
        Some(rest) => {
            let length = rest.encode_utf16().count();
            (1..=300).contains(&length) && !rest.chars().any(is_js_whitespace)
        }
        None => false,
    }
}

/// A relay's JSON answer: `{ ok?, error?, pr?: { url? } }`. Anything that is not an object reads as `{}`.
///
/// PORT-NOTE: `error` is read only when it is text (TS showed whatever JSON value the relay sent there).
struct RelayBody {
    /// `body.ok !== false`
    ok: bool,
    error: Option<String>,
    pr_url: Option<String>,
}

async fn relay_body(res: &mut FetchResponse, deadline: Instant) -> RelayBody {
    // Not JSON: as an empty answer.
    let body = within(deadline, res.json_body())
        .await
        .unwrap_or(Value::Null);
    RelayBody {
        ok: body.get("ok") != Some(&Value::Bool(false)),
        error: body
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string),
        pr_url: body
            .get("pr")
            .and_then(|pr| pr.get("url"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

type SharedUnit = Shared<BoxFuture<'static, ()>>;
type SharedStatus = Shared<BoxFuture<'static, MetadataCloudStatus>>;
type PlainListener = Arc<dyn Fn() + Send + Sync>;
type DeliveredListener =
    Arc<dyn Fn(&str, AddedRecompState, Option<&str>, Option<&str>) + Send + Sync>;

fn done() -> SharedUnit {
    futures::future::ready(()).boxed().shared()
}

struct State {
    crypto_api: Option<Arc<dyn TokenCrypto>>,
    /// None: not read yet. Some(None): there is none, or it cannot be read on this PC.
    token: Option<Option<String>>,
    syncing: Option<SharedStatus>,
    flushing: Option<SharedUnit>,
    /// A forced flush asked for while another flush ran: it starts when that one is over.
    forced_flush: Option<SharedUnit>,
    /// The last delivery (a save's or a flush's): the next one waits for it (exclusive).
    delivering: SharedUnit,
    last_error: Option<String>,
    failures: u32,
    sync_timer: Option<JoinHandle<()>>,
    queue_timer: Option<JoinHandle<()>>,
    /// No flush before this time (after one stopped: backoff, or the relay's Retry-After).
    flush_not_before: i64,
    flush_failures: u32,
    /// The suggestion service limited the waiting edits (429 with a Retry-After): why, until something goes again.
    queue_limit: Option<MetadataQueueLimit>,
    /// Runs the flush when flush_not_before passes (one at a time).
    flush_timer: Option<JoinHandle<()>>,
    disposed: bool,
    next_listener: u64,
    /// Told when PlayOut's list of recompilations (cloud_recomps) changed.
    recomp_listeners: Vec<(u64, PlainListener)>,
    /// Told how far a waiting recompilation got once it was sent (or refused).
    recomp_delivered: Vec<(u64, DeliveredListener)>,
    /// Told when added recompilations start being sent (Suggest my edits switched on, or the owner's token works).
    sending_on: Vec<(u64, PlainListener)>,
    /// sends_recomps() when it was last looked at (emit_status), to tell `sending_on` when it turns true.
    sent_recomps: Option<bool>,
}

struct Inner {
    overlay: Arc<MetadataCloudOverlay>,
    library: Arc<dyn CloudLibrary>,
    events: Arc<EventBus>,
    log: Logger,
    app_version: String,
    all_json_url: String,
    config: JsonStore<CloudConfigFile>,
    cache: JsonStore<CloudCacheFile>,
    queue: JsonStore<QueueFile>,
    do_fetch: Fetch,
    now: CloudClock,
    state: Mutex<State>,
}

pub struct MetadataCloudService {
    inner: Arc<Inner>,
}

impl MetadataCloudService {
    pub fn new(deps: MetadataCloudDeps) -> Self {
        let debounce_ms = deps.debounce_ms.unwrap_or(400);
        let config = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("config.json"), default_config)
                .normalize(|raw| normalize_config(&raw))
                .debounce_ms(debounce_ms),
        );
        let cache = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("cache.json"), empty_cache)
                .normalize(|raw| normalize_cache(&raw))
                .debounce_ms(debounce_ms)
                // The whole cloud overrides file, read only by PlayOut: no indentation.
                .compact(true),
        );
        let queue = JsonStore::new(
            JsonStoreOptions::new(deps.dir.join("queue.json"), empty_queue)
                .normalize(|raw| normalize_queue(&raw))
                .debounce_ms(debounce_ms),
        );
        MetadataCloudService {
            inner: Arc::new(Inner {
                overlay: deps.overlay,
                library: deps.library,
                events: deps.events,
                log: deps.log,
                app_version: deps.app_version,
                all_json_url: deps
                    .all_json_url
                    .unwrap_or_else(|| METADATA_ALL_JSON_URL.to_string()),
                config,
                cache,
                queue,
                do_fetch: deps.fetch.unwrap_or_else(default_fetch),
                now: deps
                    .now
                    .unwrap_or_else(|| Arc::new(|| Utc::now().timestamp_millis())),
                state: Mutex::new(State {
                    crypto_api: deps.crypto,
                    token: None,
                    syncing: None,
                    flushing: None,
                    forced_flush: None,
                    delivering: done(),
                    last_error: None,
                    failures: 0,
                    sync_timer: None,
                    queue_timer: None,
                    flush_not_before: 0,
                    flush_failures: 0,
                    queue_limit: None,
                    flush_timer: None,
                    disposed: false,
                    next_listener: 0,
                    recomp_listeners: Vec::new(),
                    recomp_delivered: Vec::new(),
                    sending_on: Vec::new(),
                    sent_recomps: None,
                }),
            }),
        }
    }

    /// Read the files, show the cached cloud at once, hook the library's edits and start the timers.
    pub async fn start(&self) -> anyhow::Result<()> {
        let inner = &self.inner;
        let (config, cache, queue) =
            tokio::join!(inner.config.load(), inner.cache.load(), inner.queue.load());
        config?;
        cache?;
        queue?;
        // Saves a new install's random suggestion id (default_config made it).
        inner.config.mutate(|_| {});
        inner.apply_overlay();
        let weak = Arc::downgrade(inner);
        let hook: MetadataEditedHook = Arc::new(
            move |game: &Game,
                  key: Option<&str>,
                  _edit: &MetadataEdit,
                  change: &MetadataEditChange| {
                match weak.upgrade() {
                    Some(inner) => inner.on_edited(game, key, change).map(Ok).boxed(),
                    None => futures::future::ready(Ok(())).boxed(),
                }
            },
        );
        inner.library.set_metadata_edited_hook(Some(hook));
        inner.emit_status();
        drop(inner.sync());
        let unchecked = inner
            .config
            .read(|c| c.token.is_some() && c.token_state != Some(MetadataTokenState::Ok));
        if unchecked {
            let this = inner.clone();
            tokio::spawn(async move {
                // TS `.catch(() => {})`.
                let _ = catch_panic_async(this.check_token()).await;
            });
        }
        let flushing = inner.flush_queue(false);
        let weak = Arc::downgrade(inner);
        let period = Duration::from_millis(QUEUE_INTERVAL_MS as u64);
        let timer = tokio::spawn(async move {
            let mut ticks = tokio::time::interval_at(Instant::now() + period, period);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                drop(inner.flush_queue(false));
            }
        });
        {
            let mut st = inner.state.lock();
            if st.disposed {
                timer.abort();
            } else if let Some(old) = st.queue_timer.replace(timer) {
                old.abort();
            }
        }
        // What waited from an earlier run goes now, before the caller can save anything more.
        Inner::start_flush(&flushing);
        Ok(())
    }

    pub async fn dispose(&self) {
        let inner = &self.inner;
        {
            let mut st = inner.state.lock();
            st.disposed = true;
            if let Some(timer) = st.sync_timer.take() {
                timer.abort();
            }
            if let Some(timer) = st.queue_timer.take() {
                timer.abort();
            }
        }
        inner.clear_flush_timer();
        inner.library.set_metadata_edited_hook(None);
        tokio::join!(
            inner.config.flush(),
            inner.cache.flush(),
            inner.queue.flush()
        );
    }

    // --- status -----------------------------------------------------------------------------------

    pub fn status(&self) -> MetadataCloudStatus {
        self.inner.status()
    }

    // --- all.json ---------------------------------------------------------------------------------

    /// Download all.json now (one download at a time); the next one is scheduled from its result.
    pub fn sync(&self) -> BoxFuture<'static, MetadataCloudStatus> {
        self.inner.sync().boxed()
    }

    // --- configuration and the owner token --------------------------------------------------------

    pub async fn set_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> anyhow::Result<MetadataCloudStatus> {
        self.inner.set_config(patch).await
    }

    /// Ask GitHub whether the token works and may write to the metadata repository.
    pub async fn check_token(&self) -> MetadataCloudStatus {
        self.inner.check_token().await
    }

    /// The relay this PC uses ('' while none is known): the PlayOut database contributes through the same relay.
    pub fn relay_endpoint(&self) -> String {
        self.inner.relay_url()
    }

    /// The install's random id (config.json clientId), sent with suggestions and contributions; not tied to the user.
    pub fn install_id(&self) -> String {
        self.inner.config.read(|c| c.client_id.clone())
    }

    /// Owner: write the relay URL to the repository's config.json, so every PlayOut learns it with all.json.
    pub async fn share_relay_url(&self) -> anyhow::Result<()> {
        self.inner.share_relay_url().await
    }

    // --- edits: publish or suggest ---------------------------------------------------------------

    /// The library's edited hook: publish (owner) or suggest the fields the user just saved.
    pub fn on_edited(
        &self,
        game: &Game,
        key: Option<&str>,
        change: &MetadataEditChange,
    ) -> BoxFuture<'static, ()> {
        self.inner.on_edited(game, key, change)
    }

    /// Try every waiting edit again (at start, hourly, when a relay or a token appears). Stops at the first edit that
    /// cannot go now (no relay, unreachable, 429 / 5xx, token refused: the rest would fail the same way) and backs
    /// off; `force` (a new relay or token) skips the backoff.
    pub fn flush_queue(&self, force: bool) -> BoxFuture<'static, ()> {
        self.inner.flush_queue(force).boxed()
    }

    // --- recompilations added in the browser ------------------------------------------------------

    /// PlayOut's list of recompilations: all.json's `recomps`, with the owner's publishes it does not carry yet.
    pub fn cloud_recomps(&self) -> Vec<CloudRecomp> {
        self.inner.cloud_recomps()
    }

    /// Call `listener` whenever cloud_recomps() changes; returns the way to stop.
    pub fn on_cloud_recomps(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        let id = {
            let mut st = self.inner.state.lock();
            st.next_listener += 1;
            let id = st.next_listener;
            st.recomp_listeners.push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner
                    .state
                    .lock()
                    .recomp_listeners
                    .retain(|(other, _)| *other != id);
            }
        })
    }

    /// Call `listener` (id, state, the pull request, why it was refused) with how far a waiting recompilation got
    /// once a flush sent it; returns the way to stop.
    pub fn on_recomp_delivered(
        &self,
        listener: impl Fn(&str, AddedRecompState, Option<&str>, Option<&str>) + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = {
            let mut st = self.inner.state.lock();
            st.next_listener += 1;
            let id = st.next_listener;
            st.recomp_delivered.push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner
                    .state
                    .lock()
                    .recomp_delivered
                    .retain(|(other, _)| *other != id);
            }
        })
    }

    /// Call `listener` when added recompilations start being sent (Suggest my edits switched on, or the owner's token
    /// works now): adds made while sending was off are sent then. Returns the way to stop.
    pub fn on_sending_recomps(&self, listener: impl Fn() + Send + Sync + 'static) -> Unsubscribe {
        let sends = self.inner.sends_recomps();
        let id = {
            let mut st = self.inner.state.lock();
            if st.sent_recomps.is_none() {
                st.sent_recomps = Some(sends);
            }
            st.next_listener += 1;
            let id = st.next_listener;
            st.sending_on.push((id, Arc::new(listener)));
            id
        };
        let weak = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner
                    .state
                    .lock()
                    .sending_on
                    .retain(|(other, _)| *other != id);
            }
        })
    }

    /// Whether an added recompilation is sent at all: by the owner, or while Suggest my edits is on.
    pub fn sends_recomps(&self) -> bool {
        self.inner.sends_recomps()
    }

    /// Send a recompilation added in the browser: the owner publishes it, anyone else suggests it. It waits in the
    /// queue first (and stays there while it cannot go: no relay, unreachable, rate limited). How far it got:
    /// 'published', 'suggested' (with the pull request), 'queued' (waits), 'local' (sending is off; or it was
    /// refused, with `refused`), or None: a flush sent it meanwhile (and told the on_recomp_delivered listeners), or
    /// it was withdrawn.
    pub fn submit_recomp(
        &self,
        input: SubmitRecompOptions,
    ) -> BoxFuture<'static, RecompSendResult> {
        self.inner.submit_recomp(input)
    }

    /// Ids of the recompilations waiting to be sent.
    pub fn queued_recomp_ids(&self) -> Vec<String> {
        self.inner
            .queue
            .read(|q| q.recomps.iter().map(|r| r.id.clone()).collect())
    }

    /// Take a waiting recompilation out of the queue (the user removed it): it is never sent.
    pub fn withdraw_recomp(&self, id: &str) {
        if !self
            .inner
            .queue
            .read(|q| q.recomps.iter().any(|r| r.id == id))
        {
            return;
        }
        self.inner
            .queue
            .mutate(|q| q.recomps.retain(|r| r.id != id));
    }

    // --- owner: suggestions -----------------------------------------------------------------------

    /// The open pull requests labelled 'suggestion', each with its fields' cloud value -> suggested value.
    pub async fn suggestions(&self) -> anyhow::Result<Vec<MetadataSuggestion>> {
        self.inner.suggestions().await
    }

    /// Approve or reject (close, and delete the relay's branch) one suggestion. `reviewed_sha`: the head the owner
    /// reviewed (MetadataSuggestion.head_sha), required to approve; refused when the pull request moved on since.
    pub async fn resolve_suggestion(
        &self,
        number: i64,
        action: MetadataSuggestionAction,
        reviewed_sha: Option<&str>,
    ) -> anyhow::Result<()> {
        self.inner
            .resolve_suggestion(number, action, reviewed_sha)
            .await
    }
}
