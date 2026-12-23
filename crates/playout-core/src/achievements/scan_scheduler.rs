// The scheduling shared by the background achievements scans (Steam, RetroAchievements, GOG, Epic): a game is read once
// when it joins the library and again only once it was played after its last read. The record of those reads is a
// JSON file per scan; a failed read waits out a growing pause and, after SCAN_PARK_AFTER failures in a row, waits for a
// play (or a sign-in, an import, the next start). A rate limit, a Retry-After or no network pauses the whole scan.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{Game, PlaySession};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use super::gog::js::js_date_parse;
use crate::scrapers::http::HttpError;

/// The longest a failed scan step waits.
pub const SCAN_BACKOFF_MAX_MS: i64 = 6 * 60 * 60 * 1000;
/// A game whose read failed this many times in a row is no longer retried on a timer (only after a play, etc.).
pub const SCAN_PARK_AFTER: u32 = 5;

/// `seen` is absent, null or a text in the file: a present null must stay apart from an absent key.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// A game's line in a scan record: when it was last read, and what happened since.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ScanEntry {
    /// When the store last answered for the game (epoch ms); absent while its reads only failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// The game's last played then (null: none): a later one since = played since (here, on a paired PC).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub seen: Option<Option<String>>,
    /// When a PlayOut play session of the game ended (epoch ms): after `at` = read again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played_at: Option<i64>,
    /// Failed reads in a row, and when the next one may run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fails: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_at: Option<i64>,
    /// Failed SCAN_PARK_AFTER times in a row (epoch ms): no timed retry, only after a play, a sign-in or a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_at: Option<i64>,
}

impl AsRef<ScanEntry> for ScanEntry {
    fn as_ref(&self) -> &ScanEntry {
        self
    }
}

impl AsMut<ScanEntry> for ScanEntry {
    fn as_mut(&mut self) -> &mut ScanEntry {
        self
    }
}

/// A line of a scan record (TS: `E extends ScanEntry`): ScanEntry itself, or a struct that holds one
/// (`#[serde(flatten)] scan: ScanEntry` next to the scan's own fields) and gives it through `AsRef` / `AsMut`.
pub trait ScanEntryLike:
    AsRef<ScanEntry>
    + AsMut<ScanEntry>
    + Clone
    + Default
    + Serialize
    + DeserializeOwned
    + Send
    + 'static
{
}

impl<T> ScanEntryLike for T where
    T: AsRef<ScanEntry>
        + AsMut<ScanEntry>
        + Clone
        + Default
        + Serialize
        + DeserializeOwned
        + Send
        + 'static
{
}

/// The record of a scan, game id -> line, in the file's order.
pub type ScanEntries<E> = IndexMap<String, E>;
/// The record as the scans share it: it is changed between awaits, never held across one.
pub type ScanTable<E> = Arc<Mutex<ScanEntries<E>>>;

pub(crate) fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// JavaScript's `Date.parse` for the dates PlayOut writes and reads: ISO 8601 with a zone (`toISOString()`), a date
/// alone ('YYYY', 'YYYY-MM', 'YYYY-MM-DD': UTC, as in JS) and a date and time without a zone (local time, as in JS),
/// with the seconds left out or not. None (JS: NaN) for anything else.
pub(crate) fn date_parse_ms(iso: &str) -> Option<i64> {
    js_date_parse(iso).map(|at| at.timestamp_millis())
}

/// The runtime to start a task on: the one of this thread, else the one the scan was made in (the library's changes
/// may be told from a thread of their own, outside any runtime).
fn runtime_or(made_in: &Option<Handle>) -> Option<Handle> {
    Handle::try_current().ok().or_else(|| made_in.clone())
}

/// A parked game gets one more try (a new start, a sign-in, an import).
pub fn unpark(entry: &mut ScanEntry) {
    if entry.parked_at.is_none() {
        return;
    }
    entry.parked_at = None;
    entry.fails = None;
}

/// The wait after `fails` failures in a row: `baseMs`, doubled each time, up to SCAN_BACKOFF_MAX_MS.
pub fn scan_backoff(base_ms: i64, fails: u32) -> i64 {
    // In floating point, as in JS: the doubling runs past any integer long before the cap is taken.
    let doubled = base_ms as f64 * 2f64.powi(fails.saturating_sub(1).min(4096) as i32);
    doubled.min(SCAN_BACKOFF_MAX_MS as f64) as i64
}

/// A rate limit, a network failure or a Retry-After: everything waits, not just the game asked about.
pub fn shared_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpError>().is_some_and(|http| {
        let status = http.status as i64;
        status == 429 || status == 0 || http.retry_after_ms.is_some()
    })
}

/// The wait a server asked for (Retry-After), 0 when none.
pub fn asked_wait(err: &anyhow::Error) -> i64 {
    err.downcast_ref::<HttpError>()
        .and_then(|http| http.retry_after_ms)
        .map_or(0, |ms| ms as i64)
}

/// These games' reads failed once more: each waits longer than the last time, or is parked after SCAN_PARK_AFTER
/// failures in a row. Returns when the first of them may be read again (Infinity: all parked). `now`: this moment
/// when None.
pub fn fail_entries<E: ScanEntryLike>(
    table: &mut ScanEntries<E>,
    ids: &[String],
    base_ms: i64,
    err: &anyhow::Error,
    now: Option<i64>,
) -> f64 {
    let now = now.unwrap_or_else(now_ms);
    let asked = asked_wait(err);
    let mut retry = f64::INFINITY;
    for id in ids {
        let mut entry = table.get(id).cloned().unwrap_or_default();
        let scan = entry.as_mut();
        let fails = scan.fails.unwrap_or(0).saturating_add(1);
        scan.retry_at = None;
        scan.fails = Some(fails);
        if fails >= SCAN_PARK_AFTER {
            scan.parked_at = Some(now);
            table.insert(id.clone(), entry);
            continue;
        }
        // A server may ask for any wait at all: one past the end of time must not wrap round to "now".
        let retry_at = now.saturating_add(scan_backoff(base_ms, fails).max(asked));
        scan.retry_at = Some(retry_at);
        table.insert(id.clone(), entry);
        retry = retry.min(retry_at as f64);
    }
    retry
}

/// What the scans read of a game to tell whether it was played (TS: `Pick<Game, 'lastPlayed'>`): a Game, or its
/// last played alone.
pub trait HasLastPlayed {
    fn last_played(&self) -> Option<&str>;
}

impl HasLastPlayed for Game {
    fn last_played(&self) -> Option<&str> {
        self.last_played.as_deref()
    }
}

impl HasLastPlayed for Option<&str> {
    fn last_played(&self) -> Option<&str> {
        *self
    }
}

impl HasLastPlayed for Option<String> {
    fn last_played(&self) -> Option<&str> {
        self.as_deref()
    }
}

impl<T: HasLastPlayed + ?Sized> HasLastPlayed for &T {
    fn last_played(&self) -> Option<&str> {
        (**self).last_played()
    }
}

/// Played after `since`: a PlayOut session ended (or a paired PC's session arrived) after it, or the game's last played
/// changed to a later time than the one seen at the last read and after it (compared with the value seen, so a clock
/// ahead of this PC's cannot keep the game due).
pub fn played_after(
    game: &(impl HasLastPlayed + ?Sized),
    entry: &ScanEntry,
    since: i64,
    last_session: Option<i64>,
) -> bool {
    if entry.played_at.is_some_and(|played_at| played_at > since) {
        return true;
    }
    if last_session.is_some_and(|session| session > since) {
        return true;
    }
    let game_last_played = game.last_played();
    let seen_text = entry.seen.as_ref().and_then(|seen| seen.as_deref());
    // An empty text is no date (JS: falsy), yet still a value of its own in the comparison with the one seen.
    let last_played = game_last_played
        .filter(|text| !text.is_empty())
        .and_then(date_parse_ms);
    if let Some(last_played) = last_played {
        if last_played > since && game_last_played != seen_text {
            let seen = seen_text
                .filter(|text| !text.is_empty())
                .and_then(date_parse_ms);
            if seen.is_none_or(|seen| last_played > seen) {
                return true;
            }
        }
    }
    false
}

/// Whether a game is due: never read, a failed read whose wait is over, or played after its last read (`playedSince`).
/// A parked game waits for a play.
pub fn scan_due(
    entry: Option<&ScanEntry>,
    now: i64,
    played_since: impl FnOnce(i64) -> bool,
) -> bool {
    let Some(entry) = entry else {
        return true;
    };
    if let Some(parked_at) = entry.parked_at {
        return played_since(parked_at.max(entry.at.unwrap_or(0)));
    }
    if entry
        .retry_at
        .is_some_and(|retry_at| retry_at != 0 && now < retry_at)
    {
        return false;
    }
    match entry.at {
        None => true,
        Some(at) => played_since(at),
    }
}

/// The record a game's answer leaves: when it was read and the last played seen then. A session that ended after the
/// read keeps the game due.
pub fn read_entry(
    game: &(impl HasLastPlayed + ?Sized),
    previous: Option<&ScanEntry>,
    at: i64,
) -> ScanEntry {
    let played_at = previous
        .and_then(|entry| entry.played_at)
        .filter(|played_at| *played_at != 0 && *played_at > at);
    ScanEntry {
        at: Some(at),
        seen: Some(game.last_played().map(str::to_string)),
        played_at,
        ..ScanEntry::default()
    }
}

/// When each game's newest play session reached this PC (epoch ms): a paired PC's from its sync, one here from its end.
pub fn last_session_times(sessions: &[PlaySession]) -> HashMap<String, i64> {
    let mut out: HashMap<String, i64> = HashMap::new();
    for session in sessions {
        let text = session
            .synced_at
            .as_deref()
            .or(session.ended_at.as_deref())
            .unwrap_or("");
        let Some(when) = date_parse_ms(text) else {
            continue;
        };
        if when > out.get(&session.game_id).copied().unwrap_or(0) {
            out.insert(session.game_id.clone(), when);
        }
    }
    out
}

// --- the record file ------------------------------------------------------------------

/// Writes the record: the file and its whole content (the scans give their JSON writer).
pub type ScanWrite =
    Arc<dyn Fn(PathBuf, Value) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// The options of [`create_scan_record`].
#[derive(Clone)]
pub struct CreateScanRecordOptions {
    pub file: PathBuf,
    /// Whether a game id is still in the library (others leave the record on save).
    pub keep: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub write: ScanWrite,
    pub on_save_error: Arc<dyn Fn(&anyhow::Error) + Send + Sync>,
}

type PendingChange<E> = Box<dyn FnOnce(&mut ScanEntries<E>) + Send>;

struct ScanRecordInner<E> {
    options: CreateScanRecordOptions,
    table: tokio::sync::OnceCell<ScanTable<E>>,
    pending: Mutex<Vec<PendingChange<E>>>,
    /// The runtime the record was made in.
    runtime: Option<Handle>,
}

/// A scan's record file, read once and shared.
pub struct ScanRecord<E> {
    inner: Arc<ScanRecordInner<E>>,
}

impl<E> Clone for ScanRecord<E> {
    fn clone(&self) -> Self {
        ScanRecord {
            inner: self.inner.clone(),
        }
    }
}

impl<E: ScanEntryLike> ScanRecord<E> {
    /// The record, read once (parked games get one more try on every start).
    pub async fn load(&self) -> ScanTable<E> {
        let inner = &self.inner;
        let table = inner
            .table
            .get_or_init(|| async {
                let mut read: ScanEntries<E> = IndexMap::new();
                // No record yet (or not one): every game is new to the scan.
                if let Ok(text) = tokio::fs::read_to_string(&inner.options.file).await {
                    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
                    if let Ok(Value::Object(lines)) = serde_json::from_str::<Value>(text) {
                        for (id, line) in lines {
                            // PORT-NOTE: TS took every value as a line unchecked; a line that is not one is left
                            // out here (its game is new to the scan).
                            if let Ok(entry) = serde_json::from_value::<E>(line) {
                                read.insert(id, entry);
                            }
                        }
                    }
                }
                // A new start: games parked after failing again and again get one more try.
                for entry in read.values_mut() {
                    unpark(entry.as_mut());
                }
                let pending = std::mem::take(&mut *inner.pending.lock());
                for change in pending {
                    change(&mut read);
                }
                Arc::new(Mutex::new(read))
            })
            .await
            .clone();
        // A change asked for between the read's end and the record being there.
        let late = std::mem::take(&mut *inner.pending.lock());
        if !late.is_empty() {
            let mut entries = table.lock();
            for change in late {
                change(&mut entries);
            }
        }
        table
    }

    /// Written (games that left the library leave it first).
    pub async fn save(&self) {
        let Some(table) = self.inner.table.get() else {
            return;
        };
        let options = &self.inner.options;
        let value = {
            let mut entries = table.lock();
            entries.retain(|id, _| (options.keep)(id));
            serde_json::to_value(&*entries)
        };
        let written = match value {
            Ok(value) => (options.write)(options.file.clone(), value).await,
            Err(err) => Err(err.into()),
        };
        if let Err(err) = written {
            (options.on_save_error)(&err);
        }
    }

    /// The record when it was read already, else None.
    pub fn loaded(&self) -> Option<ScanTable<E>> {
        self.inner.table.get().cloned()
    }

    /// Change the record now when read, else once it is (a reset before the first read).
    pub fn change(&self, change: impl FnOnce(&mut ScanEntries<E>) + Send + 'static) {
        let mut pending = self.inner.pending.lock();
        match self.inner.table.get() {
            Some(table) => {
                drop(pending);
                change(&mut table.lock());
                // Saved without waiting, as in TS (`void save()`); outside a runtime there is nothing to save with.
                if let Some(runtime) = runtime_or(&self.inner.runtime) {
                    let record = self.clone();
                    runtime.spawn(async move { record.save().await });
                }
            }
            None => pending.push(Box::new(change)),
        }
    }
}

pub fn create_scan_record<E: ScanEntryLike>(options: CreateScanRecordOptions) -> ScanRecord<E> {
    ScanRecord {
        inner: Arc::new(ScanRecordInner {
            options,
            table: tokio::sync::OnceCell::new(),
            pending: Mutex::new(Vec::new()),
            runtime: Handle::try_current().ok(),
        }),
    }
}

// --- the runner -----------------------------------------------------------------------

/// One pass of a scan.
pub type ScanPass = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

#[derive(Clone)]
pub struct ScanRunnerOptions {
    /// The first pass waits this long after start (0: none until run or kick).
    pub start_delay_ms: i64,
    /// How long kick waits for more changes.
    pub kick_delay_ms: i64,
    /// The first pause after a failed step (doubled each failure in a row).
    pub backoff_ms: i64,
    /// One pass of the scan.
    pub pass: ScanPass,
    /// A pass threw.
    pub on_error: Arc<dyn Fn(&anyhow::Error) + Send + Sync>,
}

type RunningPass = Shared<BoxFuture<'static, ()>>;

struct ScanRunnerState {
    disposed: bool,
    started: bool,
    start_timer: Option<AbortHandle>,
    /// The timer set to run a pass: its number (a timer that fires knows whether it is still the one) and its task.
    timer: Option<(u64, AbortHandle)>,
    timer_at: Instant,
    timers: u64,
    paused_until: Option<Instant>,
    pause_fails: u32,
    running: Option<RunningPass>,
    again: bool,
}

struct ScanRunnerInner {
    options: ScanRunnerOptions,
    state: Mutex<ScanRunnerState>,
    /// The runtime the runner was made in.
    runtime: Option<Handle>,
}

/// Runs a scan's passes one at a time, on its timers.
///
/// PORT-NOTE: the timers and the passes are tokio tasks, so a runner is made inside a tokio runtime (it may then be
/// used from any thread); its clock is tokio's (a paused test clock moves it), which only the waits between passes
/// read.
#[derive(Clone)]
pub struct ScanRunner {
    inner: Arc<ScanRunnerInner>,
}

/// Clears `running` when a pass panicked (TS: `finally { running = null }`).
struct RunningGuard {
    inner: Arc<ScanRunnerInner>,
    armed: bool,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if self.armed {
            self.inner.state.lock().running = None;
        }
    }
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

impl ScanRunner {
    /// The runtime this runner's tasks run on (None: made and called outside any).
    pub(crate) fn runtime(&self) -> Option<Handle> {
        runtime_or(&self.inner.runtime)
    }

    /// Run a pass now (one at a time: a call during a pass runs another right after it). Not before the start delay.
    /// The pass runs whether or not the answer is awaited; the answer ends when the passes under way did.
    pub fn run(&self) -> BoxFuture<'static, ()> {
        let mut state = self.inner.state.lock();
        if state.disposed || !state.started {
            return futures::future::ready(()).boxed();
        }
        if let Some(running) = state.running.clone() {
            state.again = true;
            return running.boxed();
        }
        let Some(runtime) = self.runtime() else {
            return futures::future::ready(()).boxed();
        };
        let inner = self.inner.clone();
        // This pass starts now (TS ran it up to its first await inside this call): a call made from here on asks for
        // another one after it.
        state.again = false;
        let task = runtime.spawn(async move {
            let mut guard = RunningGuard {
                inner: inner.clone(),
                armed: true,
            };
            // Wait for the state's lock first, so `running` is set before the pass does anything.
            drop(inner.state.lock());
            loop {
                let pass = (inner.options.pass)();
                if let Err(err) = crate::main_process::caught(pass).await {
                    (inner.options.on_error)(&err);
                }
                let done = {
                    let mut state = inner.state.lock();
                    let done = !(state.again && !state.disposed);
                    if done {
                        state.running = None;
                    } else {
                        // The next pass starts now.
                        state.again = false;
                    }
                    done
                };
                if done {
                    break;
                }
            }
            guard.armed = false;
        });
        let running: RunningPass = async move {
            let _ = task.await;
        }
        .boxed()
        .shared();
        state.running = Some(running.clone());
        running.boxed()
    }

    /// Run a pass in `ms`, unless one is already set to run sooner.
    pub fn schedule(&self, ms: i64) {
        let mut state = self.inner.state.lock();
        if state.disposed || !state.started {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        let fire_at = Instant::now() + millis(ms);
        if state.timer.is_some() && state.timer_at <= fire_at {
            return;
        }
        if let Some((_, timer)) = state.timer.take() {
            timer.abort();
        }
        state.timer_at = fire_at;
        state.timers += 1;
        let id = state.timers;
        let runner = self.clone();
        let task = runtime.spawn(async move {
            tokio::time::sleep_until(fire_at).await;
            {
                let mut state = runner.inner.state.lock();
                match state.timer {
                    Some((current, _)) if current == id => state.timer = None,
                    _ => return,
                }
            }
            drop(runner.run());
        });
        state.timer = Some((id, task.abort_handle()));
    }

    /// Things changed: a pass once they settle (a pause after a failure is not cut short).
    pub fn kick(&self) {
        {
            let state = self.inner.state.lock();
            if state.disposed || !state.started {
                return;
            }
        }
        self.schedule(self.inner.options.kick_delay_ms.max(self.paused_for()));
    }

    /// The whole scan pauses after a failure (longer each failure in a row, at least `asked`); returns the wait.
    pub fn pause(&self, asked: Option<i64>) -> i64 {
        let wait = {
            let mut state = self.inner.state.lock();
            state.pause_fails = state.pause_fails.saturating_add(1);
            let wait = scan_backoff(self.inner.options.backoff_ms, state.pause_fails)
                .max(asked.unwrap_or(0));
            state.paused_until = Some(Instant::now() + millis(wait));
            wait
        };
        self.schedule(wait);
        wait
    }

    /// How long the pause still lasts (0: none).
    pub fn paused_for(&self) -> i64 {
        let Some(paused_until) = self.inner.state.lock().paused_until else {
            return 0;
        };
        let left = paused_until.saturating_duration_since(Instant::now());
        // Whole milliseconds, rounded up: a pass set for the pause's end must not be taken for an earlier one.
        left.as_nanos().div_ceil(1_000_000).min(i64::MAX as u128) as i64
    }

    /// A whole pass went through: the next failure starts the pause over.
    pub fn passed(&self) {
        self.inner.state.lock().pause_fails = 0;
    }

    /// Forget the pause (the credential changed).
    pub fn clear_pause(&self) {
        let mut state = self.inner.state.lock();
        state.paused_until = None;
        state.pause_fails = 0;
    }

    pub fn started(&self) -> bool {
        self.inner.state.lock().started
    }

    pub fn dispose(&self) {
        let mut state = self.inner.state.lock();
        state.disposed = true;
        if let Some(timer) = state.start_timer.take() {
            timer.abort();
        }
        if let Some((_, timer)) = state.timer.take() {
            timer.abort();
        }
    }
}

pub fn create_scan_runner(options: ScanRunnerOptions) -> ScanRunner {
    let started = options.start_delay_ms <= 0;
    let start_delay_ms = options.start_delay_ms;
    let runner = ScanRunner {
        inner: Arc::new(ScanRunnerInner {
            options,
            state: Mutex::new(ScanRunnerState {
                disposed: false,
                started,
                start_timer: None,
                timer: None,
                timer_at: Instant::now(),
                timers: 0,
                paused_until: None,
                pause_fails: 0,
                running: None,
                again: false,
            }),
            runtime: Handle::try_current().ok(),
        }),
    };
    if !started {
        let timed = runner.clone();
        let mut state = runner.inner.state.lock();
        let task = tokio::spawn(async move {
            tokio::time::sleep(millis(start_delay_ms)).await;
            {
                let mut state = timed.inner.state.lock();
                if state.disposed {
                    return;
                }
                state.start_timer = None;
                state.started = true;
            }
            drop(timed.run());
        });
        state.start_timer = Some(task.abort_handle());
        drop(state);
    }
    runner
}
