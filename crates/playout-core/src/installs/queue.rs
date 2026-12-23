// The install queue (docs/ARCHITECTURE.md §4.8 "Install queue"): one game downloads at a time, whatever the store,
// and a ROM download from another PC waits its turn too. Two stores downloading at once only split the connection
// and the disk, and the user asked for one download at a time. Each kind of entry has a runner that does the actual
// work (installs/mod.rs for store installs, streaming_service.rs for ROM downloads); the queue only decides who
// goes next. It is saved on every change, so a restart resumes the download that was running and keeps the line.
//
// Stopping is by run, never by game id: each start gets its own abort signal and returns its own `stop`, which undoes
// exactly what that start created. A game removed and added again while its first start still runs therefore never
// has the new run's watch or job stopped by the old one, and the new run only starts once the old one settled.
//
// PORT-NOTE: the TypeScript relied on JavaScript's single thread: everything between two `await`s ran undisturbed,
// and a runner called in the middle of it could call back into the queue. Here each such stretch is one "turn": it
// holds a re-entrant lock (so another thread waits, and a runner or event listener called during the turn may call
// back into the queue from the same thread), and the state itself is only borrowed for the moments it is read or
// changed, never while a runner, the log or the event bus is called.
//
// PORT-NOTE: a run that starts because the line moved on (a download ended, was removed or paused, `poke`) is
// started on a task of its own. As in TypeScript the entry is already the active one when the call that moved the
// line returns; the runner's `start` itself is first polled a moment later, where TypeScript ran it up to its first
// `await` at once.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::{Mutex, ReentrantMutex, ReentrantMutexGuard};
use playout_shared::translate_vars;
use playout_shared::types::{
    InstallQueueEntry, InstallQueueEntryKind, InstallQueueEntrySource, InstallQueueEntryState,
    PlayOutEvent,
};
use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::events::EventBus;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async};
use crate::store::json_store::{JsonStore, JsonStoreOptions};

pub type InstallQueueKind = InstallQueueEntryKind;

/// What a caller adds; the queue sets the state and the time.
#[derive(Debug, Clone, PartialEq)]
pub struct InstallQueueItem {
    pub game_id: String,
    pub title: String,
    pub kind: InstallQueueEntryKind,
    pub source: InstallQueueEntrySource,
    /// Where it comes from, for display: the store's name ('Steam') or the host's name.
    pub from: String,
}

/// How a download ended, when not simply over (TS `'retry' | 'finished'`; `None` is the TS `void`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallQueueOutcome {
    /// Its source could not be reached: the entry stays in the queue, waiting at its place.
    Retry,
    /// It ended for good although it was stopped meanwhile.
    Finished,
}

/// Why a run is stopped (TS `'pause' | undefined`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallQueueStopReason {
    /// The user paused it: the runner keeps what it has, so a later start continues, and shows it as paused.
    Pause,
}

/// TS `(reason?: 'pause') => void`.
pub type InstallQueueStop = Arc<dyn Fn(Option<InstallQueueStopReason>) + Send + Sync>;

/// What one start set going: `stop` undoes exactly that (its own watch or job), never anything else of the game.
#[derive(Default)]
pub struct InstallQueueStart {
    pub error: Option<String>,
    /// Settles when the download ended in any way (done, failed, cancelled, stopped). No `done` counts as ended at
    /// once. Settling with `Retry` keeps the entry in the queue as waiting at its place instead of dropping it (its
    /// source could not be reached); the runner's `ready` then holds it back until the runner pokes the queue.
    /// `Finished`: it ended for good although it was stopped meanwhile (a pause that came after the transfer, while
    /// the game was being added): an entry paused by that stop leaves the queue instead of waiting paused for a
    /// download already done.
    pub done: Option<BoxFuture<'static, Option<InstallQueueOutcome>>>,
    /// Stop what this start created (its tracker watch, its ROM job); safe to call more than once. Reason `Pause`:
    /// the user paused it (the runner keeps what it has, so a later start continues, and shows it as paused, not
    /// cancelled).
    pub stop: Option<InstallQueueStop>,
}

#[derive(Clone)]
pub struct InstallQueueStartOptions {
    /// It was the active one when PlayOut closed, so the store or the partial files may already have it.
    pub resumed: bool,
    /// The runner said, in an earlier run of PlayOut, that the hand-off was done (`mark_handed_off`); false for a
    /// new start, and for a resumed entry whose hand-off may not have happened (PlayOut closed during it).
    pub handed_off: bool,
    /// The hand-off is done (the store was asked): saved with the entry, so a restart only resumes watching.
    pub mark_handed_off: Arc<dyn Fn() + Send + Sync>,
    pub signal: CancellationToken,
}

/// The options of `InstallQueueRunner::pause_active`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PauseActiveOptions {
    pub resumed: bool,
}

/// How a runner pauses its active entry (TS `'stop' | 'hold'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InstallQueuePauseMode {
    Stop,
    Hold,
}

/// PORT-NOTE: the optional TS methods are methods with a default here. Where TypeScript caught what `ready`,
/// `waiting_for`, `pause_active` or a `stop` threw, a panic of theirs is caught the same way.
#[async_trait]
pub trait InstallQueueRunner: Send + Sync {
    /// Start the entry's download (its turn came). `error` ends the entry at once. `signal` aborts when the entry is
    /// no longer wanted (removed): the runner checks it after every await and then returns without creating
    /// anything or emitting; whatever it already created is undone through the `stop` it returns, which the queue
    /// calls. Two starts of one game never overlap: a start waits (bounded) until the previous run of the same game
    /// settled. An `Err` is a start error like `error`.
    async fn start(
        &self,
        entry: InstallQueueEntry,
        options: InstallQueueStartOptions,
    ) -> anyhow::Result<InstallQueueStart>;

    /// A start that nobody waits on (its turn came later) failed: shown the way the runner shows its own failures.
    fn report_error(&self, entry: &InstallQueueEntry, message: &str);

    /// At its turn: true drops the entry without a word (the game was installed meanwhile, or is gone).
    fn skip(&self, _entry: &InstallQueueEntry) -> bool {
        false
    }

    /// False holds the entry back (its source is unreachable): it keeps its place, entries after it may start, and
    /// it is looked at again when the runner calls `poke`. Default: always ready.
    fn ready(&self, _entry: &InstallQueueEntry) -> bool {
        true
    }

    /// Why a waiting entry is held back, for display (InstallQueueEntry.waiting_for: "Waiting for PC1 to come back
    /// online"); `None` when it simply waits its turn. Read on every list; the runner calls `poke` when it changes.
    fn waiting_for(&self, _entry: &InstallQueueEntry) -> Option<String> {
        None
    }

    /// The user paused the active entry. `Stop` (the default): its run is stopped (`stop(Pause)`) and it goes back
    /// to waiting, paused, at the front; the next entry starts. `Hold`: it cannot be paused from here (a store's
    /// download), so it stays the active entry, marked paused, and the line waits for it as before; the runner does
    /// what it can (opens the store's downloads page). Called only for an active entry that is not paused yet. A
    /// saved active entry that is paused is asked again at `begin` (no side effects expected then: `resumed` is
    /// true).
    fn pause_active(
        &self,
        _entry: &InstallQueueEntry,
        _options: PauseActiveOptions,
    ) -> InstallQueuePauseMode {
        InstallQueuePauseMode::Stop
    }
}

/// What `add` answers (TS `{ position: number; error?: string }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallQueueAddResult {
    pub position: i64,
    pub error: Option<String>,
}

/// The clock: epoch milliseconds.
pub type InstallQueueNow = Arc<dyn Fn() -> i64 + Send + Sync>;

pub struct InstallQueueDeps {
    /// userData/installs/queue.json
    pub state_file: PathBuf,
    pub events: EventBus,
    pub log: Logger,
    pub now: Option<InstallQueueNow>,
    /// A new run of a game waits at most this long for the previous run of the same game to settle.
    pub settle_wait_ms: Option<u64>,
}

/// A start of a game waits at most this long for the previous run of the same game to settle.
pub const SETTLE_WAIT_MS: u64 = 30_000;
/// The queue holds at most this many games; one more is refused.
pub const MAX_QUEUE_ENTRIES: usize = 1000;
pub const MAX_TITLE_LENGTH: usize = 500;
pub const MAX_FROM_LENGTH: usize = 200;
const MAX_GAME_ID_LENGTH: usize = 600;

fn is_false(value: &bool) -> bool {
    !*value
}

/// An entry as kept in queue.json. `handed_off` (main only, never in the public list): the runner said the hand-off
/// was done (the store was asked). A resumed entry without it, including one from a file written before the flag
/// existed, gets the full hand-off again: re-sending a store's install request for a game it already has is
/// harmless, while only watching a game the store was never asked for would wait for an install that never comes.
///
/// PORT-NOTE: `handedOff` and `paused` are written in this order when both are set; TypeScript wrote them in the
/// order they were set. The file is only read back by key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct StoredEntry {
    game_id: String,
    title: String,
    kind: InstallQueueEntryKind,
    source: InstallQueueEntrySource,
    from: String,
    state: InstallQueueEntryState,
    added_at: String,
    #[serde(default, skip_serializing_if = "is_false")]
    handed_off: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    paused: bool,
    /// Which entry this is while PlayOut runs (TS: the object's identity): a game removed and added again is
    /// another entry.
    #[serde(skip)]
    uid: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
struct QueueFile {
    version: u32,
    entries: Vec<StoredEntry>,
    /// Entries of a source this version does not know (a newer PlayOut's store): not in the line, written back after
    /// it.
    #[serde(skip)]
    others: Vec<Value>,
}

impl Serialize for QueueFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        /// The line, then the entries that are not in it.
        struct Entries<'a>(&'a QueueFile);
        impl Serialize for Entries<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let QueueFile {
                    entries, others, ..
                } = self.0;
                let mut list = serializer.serialize_seq(Some(entries.len() + others.len()))?;
                for entry in entries {
                    list.serialize_element(entry)?;
                }
                for other in others {
                    list.serialize_element(other)?;
                }
                list.end()
            }
        }
        let mut file = serializer.serialize_struct("QueueFile", 2)?;
        file.serialize_field("version", &self.version)?;
        file.serialize_field("entries", &Entries(self))?;
        file.end()
    }
}

/// JS `string.length`.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS `string.slice(0, max)`. PORT-NOTE: a cut that would fall inside a surrogate pair drops the whole character
/// (JavaScript kept half of it, which is no text).
fn utf16_slice(text: &str, max: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

/// A zod `z.string().min(min).max(max)` field.
fn string_field<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Option<&'a str> {
    let text = object.get(key)?.as_str()?;
    let length = utf16_len(text);
    (length >= min && length <= max).then_some(text)
}

/// A zod `z.boolean().optional()` field: `Some(false)` when absent, `None` when it is no boolean.
fn optional_flag(object: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    match object.get(key) {
        None => Some(false),
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => None,
    }
}

/// One entry of the file (the zod `entrySchema`): `None` when it is not valid. Keys the schema does not know are
/// left out.
///
/// PORT-NOTE: zod took any `source` of 1 to 40 characters and TypeScript only claimed it was a store or 'host'; an
/// entry whose source is neither cannot be in the line here: normalize keeps it for the file.
fn parse_entry(item: &Value) -> Option<StoredEntry> {
    let object = item.as_object()?;
    Some(StoredEntry {
        game_id: string_field(object, "gameId", 1, MAX_GAME_ID_LENGTH)?.to_string(),
        title: string_field(object, "title", 0, MAX_TITLE_LENGTH)?.to_string(),
        kind: object.get("kind")?.as_str()?.parse().ok()?,
        source: string_field(object, "source", 1, 40)?.parse().ok()?,
        from: string_field(object, "from", 0, MAX_FROM_LENGTH)?.to_string(),
        state: object.get("state")?.as_str()?.parse().ok()?,
        added_at: string_field(object, "addedAt", 0, 40)?.to_string(),
        handed_off: optional_flag(object, "handedOff")?,
        paused: optional_flag(object, "paused")?,
        uid: 0,
    })
}

/// Whether an entry is valid but for its source, which this version does not know.
fn of_unknown_source(item: &Value) -> bool {
    let known = item
        .as_object()
        .and_then(|object| string_field(object, "source", 1, 40))
        .map(|source| source.parse::<InstallQueueEntrySource>().is_ok());
    if known != Some(false) {
        return false;
    }
    let mut as_host = item.clone();
    as_host["source"] = Value::from("host");
    parse_entry(&as_host).is_some()
}

/// The file's entries one by one: an invalid one is dropped, never the whole line.
fn normalize(raw: Value) -> Option<QueueFile> {
    let object = raw.as_object()?;
    if object.get("version")?.as_f64() != Some(1.0) {
        return None;
    }
    let items = object.get("entries")?.as_array()?;
    let mut entries: Vec<StoredEntry> = Vec::new();
    let mut others: Vec<Value> = Vec::new();
    for item in items {
        if entries.len() + others.len() >= MAX_QUEUE_ENTRIES {
            break;
        }
        let Some(entry) = parse_entry(item) else {
            if of_unknown_source(item) {
                others.push(item.clone());
            }
            continue;
        };
        if entries.iter().any(|x| x.game_id == entry.game_id) {
            continue;
        }
        entries.push(entry);
    }
    // At most one active, and it goes first.
    let active = entries
        .iter()
        .position(|e| e.state == InstallQueueEntryState::Active);
    for (i, e) in entries.iter_mut().enumerate() {
        if Some(i) != active {
            e.state = InstallQueueEntryState::Waiting;
        }
    }
    if let Some(active) = active.filter(|at| *at > 0) {
        let entry = entries.remove(active);
        entries.insert(0, entry);
    }
    Some(QueueFile {
        version: 1,
        entries,
        others,
    })
}

/// The public shape (no main-only fields).
fn public_entry(e: &StoredEntry) -> InstallQueueEntry {
    InstallQueueEntry {
        game_id: e.game_id.clone(),
        title: e.title.clone(),
        kind: e.kind,
        source: e.source,
        from: e.from.clone(),
        state: e.state,
        added_at: e.added_at.clone(),
        waiting_for: None,
        paused: e.paused.then_some(true),
    }
}

/// TS `errorText(err)`: `err.message || String(err)`, so a failure without a message is still a failure ('Error').
fn error_text(message: String) -> String {
    if message.is_empty() {
        "Error".to_string()
    } else {
        message
    }
}

/// What a panic carried, as text (the `errorText(err)` of a TS `catch`).
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        error_text((*text).to_string())
    } else if let Some(text) = panic.downcast_ref::<String>() {
        error_text(text.clone())
    } else {
        "unknown panic".to_string()
    }
}

/// TS `try { ... } catch (err)` around a runner's callback. `catch_panic`, not a plain `catch_unwind`: the panic hook
/// would end PlayOut for a panic that is handled here.
fn guarded<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    catch_panic(f).map_err(|panic| panic_text(panic.as_ref()))
}

/// Run `task` on a task of its own and wait for it. A TypeScript promise goes on whether or not its caller still
/// waits; a Rust future stops when it is dropped, and a start dropped half-way would leave its game the active one
/// for ever. `None` only when the runtime shuts down.
async fn on_own_task<T: Send + 'static>(
    task: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    match crate::main_process::spawn_awaited(task).await {
        Ok(value) => Some(value),
        Err(err) => match err.try_into_panic() {
            Ok(panic) => crate::main_process::rethrow(panic),
            Err(_) => None,
        },
    }
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// One start of the active entry: its own abort signal and, once the start returned, its own stop.
struct Run {
    /// This run's own number (TS: the object's identity).
    id: u64,
    entry_uid: u64,
    game_id: String,
    title: String,
    from: String,
    /// TS `ac`: aborted when the entry is no longer wanted.
    token: CancellationToken,
    stop: Mutex<Option<InstallQueueStop>>,
    /// Stopped because the user paused it: its stop gets `Pause`.
    pausing: AtomicBool,
}

/// A run that began (it is the current one) and whose start has yet to be awaited.
struct RunStart {
    run: Arc<Run>,
    runner: Arc<dyn InstallQueueRunner>,
    resumed: bool,
    /// The previous run of the same game, settling: this start waits for it.
    previous: Option<CancellationToken>,
    /// This run's own "settled" mark: its number, and the token cancelled once its start and download both ended.
    settled: (u64, CancellationToken),
    /// The entry as it was when the run began, for when it is gone from the queue.
    entry: InstallQueueEntry,
}

#[derive(Default)]
struct State {
    runners: HashMap<InstallQueueKind, Arc<dyn InstallQueueRunner>>,
    entries: Vec<StoredEntry>,
    /// The run of the active entry (started this run); `None` for an active entry loaded from the file until
    /// `begin`.
    current: Option<Arc<Run>>,
    /// Per game: settles once its latest run's start and download both ended, so the next run of it may start.
    settling: HashMap<String, (u64, CancellationToken)>,
    /// Games whose last run asked for a retry (their source was unreachable): not started again until `poke`,
    /// whatever their runner's `ready` says, so a runner that forgets to hold them back cannot make the queue loop.
    held: HashSet<String>,
    begun: bool,
    disposed: bool,
    next_uid: u64,
    next_run: u64,
    next_settle: u64,
}

impl State {
    fn active(&self) -> Option<&StoredEntry> {
        self.entries
            .first()
            .filter(|e| e.state == InstallQueueEntryState::Active)
    }

    /// 0 for the active entry, else its place in line (1 = next).
    fn position(&self, index: usize) -> i64 {
        if self.active().is_some() {
            index as i64
        } else {
            index as i64 + 1
        }
    }

    fn drop_game(&mut self, game_id: &str) {
        self.entries.retain(|e| e.game_id != game_id);
        self.held.remove(game_id);
    }

    fn entry_mut(&mut self, uid: u64) -> Option<&mut StoredEntry> {
        self.entries.iter_mut().find(|e| e.uid == uid)
    }

    fn is_current(&self, r: &Run) -> bool {
        self.current.as_ref().is_some_and(|c| c.id == r.id)
    }
}

/// Where `add` stands once its own turn is over.
enum AddStep {
    Done(InstallQueueAddResult),
    /// The game is the active entry and its run began: the start is awaited.
    Run(RunStart),
}

/// Where `begin` stands once its own turn is over.
enum BeginStep {
    Nothing,
    /// A run began (the saved active entry's, or the next one's): its start is awaited.
    Run(RunStart),
}

struct Inner {
    events: EventBus,
    log: Logger,
    now: InstallQueueNow,
    settle_wait_ms: u64,
    file: JsonStore<QueueFile>,
    /// Set once the file was read (TS `loaded`).
    loaded: tokio::sync::OnceCell<()>,
    /// The runtime the queue was made on, for runs started from a thread that has none.
    runtime: Option<tokio::runtime::Handle>,
    state: ReentrantMutex<RefCell<State>>,
}

impl Inner {
    /// One turn: until the guard is dropped no other thread runs a turn of this queue.
    fn turn(&self) -> ReentrantMutexGuard<'_, RefCell<State>> {
        self.state.lock()
    }

    /// Read or change the state. `f` must not call anything outside the state (a runner, the log, the bus).
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let guard = self.state.lock();
        let mut state = guard.borrow_mut();
        f(&mut state)
    }

    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        match tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
        {
            Some(runtime) => {
                runtime.spawn(task);
            }
            None => self
                .log
                .error("install queue: no runtime to go on with; the line does not move"),
        }
    }

    async fn ensure_loaded(&self) {
        self.loaded
            .get_or_init(|| async {
                match crate::main_process::caught(self.file.load()).await {
                    Ok(data) => self.with(|s| {
                        let mut entries = data.entries;
                        for e in &mut entries {
                            s.next_uid += 1;
                            e.uid = s.next_uid;
                        }
                        s.entries = entries;
                    }),
                    Err(err) => self
                        .log
                        .error(format!("install queue could not be read: {err}")),
                }
            })
            .await;
    }

    fn save(&self) {
        let entries = self.with(|s| (!s.disposed).then(|| s.entries.clone()));
        if let Some(entries) = entries {
            self.file.mutate(|file| {
                // A game put in the line again takes its old entry's place.
                file.others.retain(|other| {
                    let id = other.get("gameId").and_then(Value::as_str);
                    !entries
                        .iter()
                        .any(|entry| Some(entry.game_id.as_str()) == id)
                });
                file.entries = entries;
            });
        }
    }

    fn changed(&self) {
        let _turn = self.turn();
        if self.with(|s| s.disposed) {
            return;
        }
        self.save();
        self.events.emit(PlayOutEvent::InstallsQueue(self.list()));
    }

    fn list(&self) -> Vec<InstallQueueEntry> {
        let _turn = self.turn();
        let (entries, runners) = self.with(|s| (s.entries.clone(), s.runners.clone()));
        entries
            .iter()
            .map(|e| {
                let mut entry = public_entry(e);
                if e.state != InstallQueueEntryState::Waiting {
                    return entry;
                }
                let reason = match runners.get(&e.kind) {
                    Some(runner) => match guarded(|| runner.waiting_for(&entry)) {
                        Ok(reason) => reason,
                        Err(err) => {
                            self.log
                                .warn(format!("{}: waiting reason failed: {err}", e.title));
                            None
                        }
                    },
                    None => None,
                };
                if let Some(reason) = reason.filter(|reason| !reason.is_empty()) {
                    entry.waiting_for = Some(utf16_slice(&reason, MAX_TITLE_LENGTH));
                }
                entry
            })
            .collect()
    }

    /// The entry `uid` as the public list shows it now, or `fallback` when it left the queue.
    fn public_of(&self, uid: u64, fallback: &InstallQueueEntry) -> InstallQueueEntry {
        self.with(|s| s.entry_mut(uid).map(|e| public_entry(e)))
            .unwrap_or_else(|| fallback.clone())
    }

    /// Whether the entry may start now (not held back by its last run or by its runner).
    fn is_ready(&self, entry: &StoredEntry, runner: &Arc<dyn InstallQueueRunner>) -> bool {
        if entry.paused || self.with(|s| s.held.contains(&entry.game_id)) {
            return false;
        }
        match guarded(|| runner.ready(&public_entry(entry))) {
            Ok(ready) => ready,
            Err(err) => {
                self.log
                    .warn(format!("{}: readiness check failed: {err}", entry.title));
                true
            }
        }
    }

    fn stop_run(&self, r: &Run) {
        let stop = r.stop.lock().clone();
        let Some(stop) = stop else {
            return;
        };
        let reason = r
            .pausing
            .load(Ordering::SeqCst)
            .then_some(InstallQueueStopReason::Pause);
        if let Err(err) = guarded(|| stop(reason)) {
            self.log
                .warn(format!("{}: could not be stopped: {err}", r.title));
        }
    }

    /// How the runner pauses this active entry: `Stop` unless it says `Hold`.
    fn pause_mode(&self, entry: &StoredEntry, resumed: bool) -> InstallQueuePauseMode {
        let runner = self.with(|s| s.runners.get(&entry.kind).cloned());
        let Some(runner) = runner else {
            return InstallQueuePauseMode::Stop;
        };
        match guarded(|| runner.pause_active(&public_entry(entry), PauseActiveOptions { resumed }))
        {
            Ok(mode) => mode,
            Err(err) => {
                self.log
                    .warn(format!("{}: pause failed: {err}", entry.title));
                InstallQueuePauseMode::Stop
            }
        }
    }

    /// Pause the active entry `uid` (not paused yet): held active (its runner cannot pause it), or its run stopped
    /// with `Pause` and the entry back to waiting, paused, at the front. The caller saves, emits and starts the next
    /// one.
    fn pause_active(&self, uid: u64) {
        let snapshot = self.with(|s| {
            s.entry_mut(uid).map(|a| {
                a.paused = true;
                a.clone()
            })
        });
        let Some(a) = snapshot else {
            return;
        };
        if self.pause_mode(&a, false) == InstallQueuePauseMode::Hold {
            self.log.info(format!(
                "{}: paused ({} keeps downloading until it is paused there)",
                a.title, a.from
            ));
            return;
        }
        let r = self.with(|s| s.current.take());
        if let Some(r) = r {
            r.pausing.store(true, Ordering::SeqCst);
            // A start still running sees the signal; what it made is stopped once it returns.
            r.token.cancel();
            self.stop_run(&r);
        }
        self.with(|s| {
            if let Some(a) = s.entry_mut(uid) {
                a.state = InstallQueueEntryState::Waiting;
                a.handed_off = false;
            }
        });
        self.log
            .info(format!("{}: paused in the install queue", a.title));
    }

    /// The first part of a run, in the caller's turn: `entry` (the active one) gets its run, which is the current
    /// one from here on.
    fn run_begin(
        &self,
        entry: &StoredEntry,
        runner: Arc<dyn InstallQueueRunner>,
        resumed: bool,
    ) -> RunStart {
        self.with(|s| {
            s.next_run += 1;
            let run = Arc::new(Run {
                id: s.next_run,
                entry_uid: entry.uid,
                game_id: entry.game_id.clone(),
                title: entry.title.clone(),
                from: entry.from.clone(),
                token: CancellationToken::new(),
                stop: Mutex::new(None),
                pausing: AtomicBool::new(false),
            });
            s.current = Some(run.clone());
            let previous = s
                .settling
                .get(&entry.game_id)
                .map(|(_, settled)| settled.clone());
            s.next_settle += 1;
            let settled = (s.next_settle, CancellationToken::new());
            s.settling.insert(entry.game_id.clone(), settled.clone());
            RunStart {
                run,
                runner,
                resumed,
                previous,
                settled,
                entry: public_entry(entry),
            }
        })
    }

    /// The run settled (its start and its download both ended): the next run of the game may start.
    fn cleanup(&self, game_id: &str, settled: &(u64, CancellationToken)) {
        settled.1.cancel();
        self.with(|s| {
            if s.settling
                .get(game_id)
                .is_some_and(|(id, _)| *id == settled.0)
            {
                s.settling.remove(game_id);
            }
        });
    }

    /// Just before the runner's start: `None` when the run is not wanted any more, else the entry to start and
    /// whether its hand-off was done in an earlier run of PlayOut.
    fn before_start(&self, start: &RunStart) -> Option<(InstallQueueEntry, bool)> {
        let _turn = self.turn();
        let r = &start.run;
        if r.token.is_cancelled() || self.with(|s| s.disposed) {
            self.cleanup(&r.game_id, &start.settled);
            return None;
        }
        let resumed = start.resumed;
        let (entry, handed_off, cleared) = self.with(|s| match s.entry_mut(r.entry_uid) {
            Some(e) => {
                let handed_off = resumed && e.handed_off;
                // A fresh start hands off again: a saved flag belonged to an earlier run.
                let cleared = !resumed && e.handed_off;
                if cleared {
                    e.handed_off = false;
                }
                (Some(public_entry(e)), handed_off, cleared)
            }
            None => (None, false, false),
        });
        if cleared {
            self.save();
        }
        Some((entry.unwrap_or_else(|| start.entry.clone()), handed_off))
    }

    /// TS `markHandedOff` of the run `r`.
    fn mark_handed_off(&self, r: &Run) {
        let _turn = self.turn();
        let marked = self.with(|s| {
            if s.disposed || !s.is_current(r) || r.token.is_cancelled() {
                return false;
            }
            match s.entry_mut(r.entry_uid) {
                Some(e) if !e.handed_off => {
                    e.handed_off = true;
                    true
                }
                _ => false,
            }
        });
        if marked {
            self.save();
        }
    }

    /// The runner's start returned: resolves with the start error when it failed (already dropped then).
    fn after_start(
        self: &Arc<Self>,
        start: &RunStart,
        mut result: InstallQueueStart,
    ) -> Option<String> {
        let _turn = self.turn();
        let r = &start.run;
        let done = result.done.take();
        if done.is_none() {
            self.cleanup(&r.game_id, &start.settled);
        }
        // JS `if (result.error)`: an empty message is no error.
        let error = result.error.take().filter(|error| !error.is_empty());
        if error.is_none() {
            *r.stop.lock() = result.stop.take();
        }
        let mut failed = None;
        // Whether the end of the download moves the line (TS: the second `done.then`).
        let mut follow = false;
        if r.token.is_cancelled() {
            // Removed while it started: what this start created is stopped, nothing else of the game.
            self.stop_run(r);
        } else if self.with(|s| !s.disposed && s.is_current(r)) {
            if let Some(error) = error {
                self.log
                    .warn(format!("{}: could not start ({error})", r.title));
                self.finish(r, false);
                failed = Some(error);
            } else {
                self.log.info(format!(
                    "{}: {} ({})",
                    r.title,
                    if start.resumed { "resumed" } else { "started" },
                    r.from
                ));
                if done.is_some() {
                    follow = true;
                } else {
                    self.finish(r, false);
                }
            }
        }
        if let Some(done) = done {
            let inner = Arc::clone(self);
            let run = Arc::clone(r);
            let settled = start.settled.clone();
            self.spawn(async move {
                // A `done` that fails (TS: rejects; here: panics) ends the download like any other end.
                let outcome = catch_panic_async(done).await;
                inner.cleanup(&run.game_id, &settled);
                if !follow {
                    return;
                }
                match outcome {
                    Ok(outcome) => inner.ended(&run, outcome),
                    Err(_) => inner.finish(&run, false),
                }
            });
        }
        failed
    }

    /// The download of the run `r` ended with `outcome`.
    fn ended(self: &Arc<Self>, r: &Run, outcome: Option<InstallQueueOutcome>) {
        let _turn = self.turn();
        if outcome == Some(InstallQueueOutcome::Finished) && !self.with(|s| s.is_current(r)) {
            self.finished_after_stop(r);
        } else {
            self.finish(r, outcome == Some(InstallQueueOutcome::Retry));
        }
    }

    /// The rest of a run that began: waits for the previous run of the game, starts the entry and resolves with the
    /// start error when it failed (already dropped then).
    async fn run_rest(self: &Arc<Self>, start: RunStart) -> Option<String> {
        // The same game removed and added again: its previous run (being stopped) ends first, so two never overlap.
        if let Some(previous) = &start.previous {
            // Settles when the previous run does, or after the wait at most.
            let _ = tokio::time::timeout(
                Duration::from_millis(self.settle_wait_ms),
                previous.cancelled(),
            )
            .await;
        }
        let (entry, handed_off) = self.before_start(&start)?;
        let mark = {
            let inner: Weak<Inner> = Arc::downgrade(self);
            let run = Arc::clone(&start.run);
            Arc::new(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.mark_handed_off(&run);
                }
            })
        };
        let options = InstallQueueStartOptions {
            resumed: start.resumed,
            handed_off,
            mark_handed_off: mark,
            signal: start.run.token.clone(),
        };
        let started = catch_panic_async(start.runner.start(entry, options)).await;
        let result = match started {
            Ok(Ok(result)) => result,
            Ok(Err(err)) => InstallQueueStart {
                error: Some(error_text(err.to_string())),
                ..Default::default()
            },
            Err(panic) => InstallQueueStart {
                error: Some(panic_text(panic.as_ref())),
                ..Default::default()
            },
        };
        self.after_start(&start, result)
    }

    /// Await a run that began on nobody's behalf (its turn came): a start that fails is reported by its runner,
    /// since nobody waits on it.
    async fn run_reported(self: &Arc<Self>, start: RunStart) {
        let runner = start.runner.clone();
        let uid = start.run.entry_uid;
        let fallback = start.entry.clone();
        if let Some(error) = self.run_rest(start).await {
            runner.report_error(&self.public_of(uid, &fallback), &error);
        }
    }

    /// A run stopped by a pause ended for good after all (it was past its transfer): its entry, waiting paused,
    /// leaves. Not when the user resumed it meanwhile (its new run decides) or it is gone.
    fn finished_after_stop(self: &Arc<Self>, r: &Run) {
        let _turn = self.turn();
        let title = self.with(|s| {
            if s.disposed {
                return None;
            }
            let e = s.entries.iter().find(|x| x.game_id == r.game_id)?;
            if e.state != InstallQueueEntryState::Waiting || !e.paused {
                return None;
            }
            let title = e.title.clone();
            s.drop_game(&r.game_id);
            Some(title)
        });
        let Some(title) = title else {
            return;
        };
        self.log.info(format!(
            "{title}: finished while it was being paused; it leaves the install queue"
        ));
        self.changed();
        self.next();
    }

    /// The run `r` of the active entry ended: it leaves and the next one starts. `retry`: its source could not be
    /// reached, so it stays in line at its place (waiting, held back until `poke`) and the next ready one starts.
    fn finish(self: &Arc<Self>, r: &Run, retry: bool) {
        let _turn = self.turn();
        let outcome = self.with(|s| {
            if s.disposed || !s.is_current(r) {
                return None;
            }
            s.current = None;
            let mut kept = None;
            let mut gone = None;
            if let Some(a) = s
                .entries
                .first_mut()
                .filter(|e| e.state == InstallQueueEntryState::Active)
            {
                if retry {
                    a.state = InstallQueueEntryState::Waiting;
                    a.handed_off = false;
                    kept = Some((a.game_id.clone(), a.title.clone(), a.from.clone()));
                } else {
                    gone = Some(a.game_id.clone());
                }
            }
            if let Some((game_id, _, _)) = &kept {
                s.held.insert(game_id.clone());
            }
            if let Some(game_id) = gone {
                s.drop_game(&game_id);
            }
            Some(kept)
        });
        let Some(kept) = outcome else {
            return;
        };
        if let Some((_, title, from)) = kept {
            self.log.info(format!(
                "{title}: kept in the install queue until {from} can be reached"
            ));
        }
        self.changed();
        self.next();
    }

    /// Pick the first ready entry when nothing runs (an entry held back keeps its place; the one picked moves to
    /// the front, as the active entry always is first) and begin its run. Nothing ready: the queue stays idle until
    /// `poke` or `add`.
    fn next_begin(&self) -> Option<RunStart> {
        let _turn = self.turn();
        'outer: loop {
            let (idle, entries, runners) = self.with(|s| {
                (
                    !s.disposed && s.begun && s.active().is_none(),
                    s.entries.clone(),
                    s.runners.clone(),
                )
            });
            if !idle {
                return None;
            }
            for entry in &entries {
                let runner = runners.get(&entry.kind).cloned();
                if let Some(runner) = &runner {
                    if !self.is_ready(entry, runner) {
                        continue;
                    }
                }
                let runner = match runner {
                    Some(runner) if !runner.skip(&public_entry(entry)) => runner,
                    other => {
                        if other.is_none() {
                            self.log.warn(format!(
                                "{}: nothing can download a {} entry; dropped",
                                entry.title,
                                entry.kind.as_str()
                            ));
                        }
                        self.with(|s| s.drop_game(&entry.game_id));
                        self.changed();
                        continue 'outer;
                    }
                };
                let picked = self.with(|s| {
                    let at = s.entries.iter().position(|e| e.uid == entry.uid)?;
                    let mut picked = s.entries.remove(at);
                    picked.state = InstallQueueEntryState::Active;
                    s.entries.insert(0, picked.clone());
                    Some(picked)
                });
                let Some(picked) = picked else {
                    // It left the queue while its runner was asked: look at the line again.
                    continue 'outer;
                };
                self.changed();
                return Some(self.run_begin(&picked, runner, false));
            }
            return None;
        }
    }

    /// Start the first ready entry when nothing runs, on a task of its own (TS `void next()`).
    fn next(self: &Arc<Self>) {
        if let Some(start) = self.next_begin() {
            let inner = Arc::clone(self);
            self.spawn(async move { inner.run_reported(start).await });
        }
    }

    fn add_begin(&self, item: InstallQueueItem) -> AddStep {
        /// What the first look at the state found.
        enum Found {
            Closing,
            At(i64),
            CannotQueue,
            Full,
            New(StoredEntry, bool, Option<Arc<dyn InstallQueueRunner>>),
        }
        let failed = |error: String| {
            AddStep::Done(InstallQueueAddResult {
                position: 0,
                error: Some(error),
            })
        };
        let _turn = self.turn();
        let added_at = iso((self.now)());
        let found = self.with(|s| {
            if s.disposed {
                return Found::Closing;
            }
            if let Some(at) = s.entries.iter().position(|e| e.game_id == item.game_id) {
                return Found::At(s.position(at));
            }
            if item.game_id.is_empty() || utf16_len(&item.game_id) > MAX_GAME_ID_LENGTH {
                return Found::CannotQueue;
            }
            if s.entries.len() >= MAX_QUEUE_ENTRIES {
                return Found::Full;
            }
            s.next_uid += 1;
            let entry = StoredEntry {
                game_id: item.game_id.clone(),
                title: utf16_slice(&item.title, MAX_TITLE_LENGTH),
                kind: item.kind,
                source: item.source,
                from: utf16_slice(&item.from, MAX_FROM_LENGTH),
                state: InstallQueueEntryState::Waiting,
                added_at,
                handed_off: false,
                paused: false,
                uid: s.next_uid,
            };
            // Nothing downloads (and no saved active entry waits for `begin`): it starts now, unless it is held
            // back.
            let idle = s.active().is_none() && (s.begun || s.entries.is_empty());
            let runner = s.runners.get(&entry.kind).cloned();
            Found::New(entry, idle, runner)
        });
        let (mut entry, idle, runner) = match found {
            Found::Closing => return failed(t_main("mainInstalls.closing", None)),
            Found::At(position) => {
                return AddStep::Done(InstallQueueAddResult {
                    position,
                    error: None,
                })
            }
            Found::CannotQueue => return failed(t_main("mainInstalls.cannotQueue", None)),
            Found::Full => {
                return failed(t_main(
                    "mainInstalls.queueFull",
                    Some(&translate_vars! { "max" => MAX_QUEUE_ENTRIES }),
                ))
            }
            Found::New(entry, idle, runner) => (entry, idle, runner),
        };
        if idle {
            let Some(runner) = runner else {
                return failed(t_main("mainInstalls.cannotStart", None));
            };
            if self.is_ready(&entry, &runner) {
                entry.state = InstallQueueEntryState::Active;
                self.with(|s| s.entries.insert(0, entry.clone()));
                self.changed();
                return AddStep::Run(self.run_begin(&entry, runner, false));
            }
        }
        // Something downloads (or waits for `begin`, or this one is held back): it waits its turn.
        self.with(|s| s.entries.push(entry));
        self.changed();
        AddStep::Done(InstallQueueAddResult {
            position: self.with(|s| s.position(s.entries.len().saturating_sub(1))),
            error: None,
        })
    }

    fn remove(self: &Arc<Self>, game_id: &str) {
        let _turn = self.turn();
        let entry = self.with(|s| s.entries.iter().find(|e| e.game_id == game_id).cloned());
        let Some(entry) = entry else {
            return;
        };
        if entry.state == InstallQueueEntryState::Active {
            let r = self.with(|s| s.current.take());
            if let Some(r) = r {
                // A start still running sees the signal; what it made is stopped once it returns.
                r.token.cancel();
                self.stop_run(&r);
            }
            self.log.info(format!(
                "{}: removed from the install queue while downloading",
                entry.title
            ));
        }
        self.with(|s| s.drop_game(game_id));
        self.changed();
        self.next();
    }

    fn move_(&self, game_id: &str, delta: i32) {
        let _turn = self.turn();
        let moved = self.with(|s| {
            let Some(i) = s.entries.iter().position(|e| e.game_id == game_id) else {
                return false;
            };
            if s.entries[i].state != InstallQueueEntryState::Waiting {
                return false;
            }
            let j = i as i64 + i64::from(delta);
            if j < 0 || j >= s.entries.len() as i64 {
                return false;
            }
            let j = j as usize;
            if s.entries[j].state != InstallQueueEntryState::Waiting {
                return false;
            }
            s.entries.swap(i, j);
            true
        });
        if moved {
            self.changed();
        }
    }

    fn pause(self: &Arc<Self>, game_id: Option<&str>) {
        let _turn = self.turn();
        let targets = self.with(|s| {
            if s.disposed {
                return None;
            }
            let targets: Vec<u64> = s
                .entries
                .iter()
                .filter(|e| !e.paused && game_id.is_none_or(|id| e.game_id == id))
                .map(|e| e.uid)
                .collect();
            if targets.is_empty() {
                return None;
            }
            // The waiting ones first, so stopping the active one never starts one of them.
            for e in &mut s.entries {
                if e.state == InstallQueueEntryState::Waiting && targets.contains(&e.uid) {
                    e.paused = true;
                }
            }
            let active = s
                .active()
                .map(|a| a.uid)
                .filter(|uid| targets.contains(uid));
            Some((targets.len(), active))
        });
        let Some((count, active)) = targets else {
            return;
        };
        if let Some(uid) = active {
            self.pause_active(uid);
        }
        self.log
            .info(format!("paused {count} game(s) in the install queue"));
        self.changed();
        self.next();
    }

    fn resume(self: &Arc<Self>, game_id: Option<&str>) {
        let _turn = self.turn();
        let count = self.with(|s| {
            if s.disposed {
                return 0;
            }
            let mut count = 0;
            for e in &mut s.entries {
                if e.paused && game_id.is_none_or(|id| e.game_id == id) {
                    e.paused = false;
                    count += 1;
                }
            }
            count
        });
        if count == 0 {
            return;
        }
        self.log
            .info(format!("resumed {count} game(s) in the install queue"));
        self.changed();
        self.next();
    }

    fn begin_step(&self) -> BeginStep {
        let next = |inner: &Inner| match inner.next_begin() {
            Some(start) => BeginStep::Run(start),
            None => BeginStep::Nothing,
        };
        let _turn = self.turn();
        let first = self.with(|s| {
            if s.begun || s.disposed {
                return None;
            }
            s.begun = true;
            let saved = if s.current.is_some() {
                None
            } else {
                s.active().cloned()
            };
            Some((saved, s.runners.clone()))
        });
        let Some((saved, runners)) = first else {
            return BeginStep::Nothing;
        };
        let Some(saved) = saved else {
            return next(self);
        };
        let runner = match runners.get(&saved.kind).cloned() {
            Some(runner) if !runner.skip(&public_entry(&saved)) => runner,
            _ => {
                self.with(|s| s.drop_game(&saved.game_id));
                self.changed();
                return next(self);
            }
        };
        // Paused: a download the queue can stop stays stopped (waiting, paused); a store's keeps being watched.
        let held_paused =
            saved.paused && self.pause_mode(&saved, true) == InstallQueuePauseMode::Hold;
        if !held_paused && !self.is_ready(&saved, &runner) {
            self.with(|s| {
                if let Some(e) = s.entry_mut(saved.uid) {
                    e.state = InstallQueueEntryState::Waiting;
                }
            });
            self.changed();
            return next(self);
        }
        BeginStep::Run(self.run_begin(&saved, runner, true))
    }

    fn poke(self: &Arc<Self>) {
        let _turn = self.turn();
        let open = self.with(|s| {
            if s.disposed {
                return false;
            }
            s.held.clear();
            true
        });
        if !open {
            return;
        }
        // The entries' waiting reasons may have changed (a host is back): the list goes out again.
        self.events.emit(PlayOutEvent::InstallsQueue(self.list()));
        if self.with(|s| s.begun && s.active().is_none()) {
            self.next();
        }
    }
}

/// The install queue (TS `InstallQueue`, made by [`create_install_queue`]). Cloning gives another handle on the
/// same queue.
#[derive(Clone)]
pub struct InstallQueue {
    inner: Arc<Inner>,
}

impl InstallQueue {
    pub fn register(&self, kind: InstallQueueKind, runner: Arc<dyn InstallQueueRunner>) {
        self.inner.with(|s| {
            s.runners.insert(kind, runner);
        });
    }

    /// Queue a game. Already queued: its place. Nothing downloading: it starts now and a start error is returned
    /// (the caller shows it), never reported too. Otherwise it waits: `position` 1 is next. The active entry is
    /// position 0. A full queue (MAX_QUEUE_ENTRIES) returns an error and adds nothing.
    pub async fn add(&self, item: InstallQueueItem) -> InstallQueueAddResult {
        self.inner.ensure_loaded().await;
        match self.inner.add_begin(item) {
            AddStep::Done(result) => result,
            AddStep::Run(start) => {
                let inner = Arc::clone(&self.inner);
                let error = on_own_task(async move { inner.run_rest(start).await }).await;
                InstallQueueAddResult {
                    position: 0,
                    error: error.flatten(),
                }
            }
        }
    }

    /// Take a game out: a waiting one just leaves, the active one is stopped and the next one starts.
    pub fn remove(&self, game_id: &str) {
        self.inner.remove(game_id);
    }

    /// Move a waiting game one place earlier (-1) or later (1); the active entry keeps its place.
    pub fn move_(&self, game_id: &str, delta: i32) {
        self.inner.move_(game_id, delta);
    }

    /// Pause a game (`None`: every game). A waiting one keeps its place but is skipped until resumed; the active
    /// one goes as its runner's `pause_active` says (stopped and back to waiting, paused, at the front, or held
    /// active). Saved.
    pub fn pause(&self, game_id: Option<&str>) {
        self.inner.pause(game_id);
    }

    /// Resume a paused game (`None`: every one): it starts in its turn, at once when nothing downloads.
    pub fn resume(&self, game_id: Option<&str>) {
        self.inner.resume(game_id);
    }

    /// The active entry first, then the waiting ones in order.
    pub fn list(&self) -> Vec<InstallQueueEntry> {
        self.inner.list()
    }

    pub fn has(&self, game_id: &str) -> bool {
        self.inner
            .with(|s| s.entries.iter().any(|e| e.game_id == game_id))
    }

    /// The game downloading now, or `None`.
    pub fn active_id(&self) -> Option<String> {
        self.inner.with(|s| s.active().map(|a| a.game_id.clone()))
    }

    /// Called once both runners are registered and the start-up scan is done (a game installed while PlayOut was
    /// closed is then known as installed): the saved active entry resumes, then the line moves on.
    pub async fn begin(&self) {
        self.inner.ensure_loaded().await;
        match self.inner.begin_step() {
            BeginStep::Nothing => {}
            BeginStep::Run(start) => {
                let inner = Arc::clone(&self.inner);
                on_own_task(async move { inner.run_reported(start).await }).await;
            }
        }
    }

    /// Something a runner's `ready` or `waiting_for` depends on changed (a host is online again): the list goes out
    /// again ('installs:queue'), entries held back are looked at again and, when nothing downloads, the first ready
    /// one starts.
    pub fn poke(&self) {
        self.inner.poke();
    }

    /// PlayOut quits: no more starts, completions are ignored and the file keeps the active entry for the next run.
    /// The queue stops when this is called, awaited or not; the returned future is the file's last save.
    pub fn dispose(&self) -> BoxFuture<'static, ()> {
        let already = self
            .inner
            .with(|s| std::mem::replace(&mut s.disposed, true));
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if already {
                return;
            }
            inner.ensure_loaded().await;
            inner.file.flush().await;
        })
    }
}

pub fn create_install_queue(deps: InstallQueueDeps) -> InstallQueue {
    let file = JsonStore::new(
        JsonStoreOptions::new(deps.state_file, || QueueFile {
            version: 1,
            entries: Vec::new(),
            others: Vec::new(),
        })
        .normalize(normalize)
        .debounce_ms(50),
    );
    let runtime = tokio::runtime::Handle::try_current().ok();
    let inner = Arc::new(Inner {
        events: deps.events,
        log: deps.log,
        now: deps
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
        settle_wait_ms: deps.settle_wait_ms.unwrap_or(SETTLE_WAIT_MS),
        file,
        loaded: tokio::sync::OnceCell::new(),
        runtime: runtime.clone(),
        state: ReentrantMutex::new(RefCell::new(State::default())),
    });
    // TS read the file as soon as the queue was made; without a runtime it is read by the first `add` or `begin`.
    if let Some(runtime) = runtime {
        let inner = Arc::clone(&inner);
        runtime.spawn(async move { inner.ensure_loaded().await });
    }
    InstallQueue { inner }
}
