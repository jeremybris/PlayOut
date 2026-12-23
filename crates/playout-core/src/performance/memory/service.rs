//! "Free up memory while PlayOut is running" (Settings › System, docs/USER-GUIDE.md): the thin part around the planner
//! (when) and the exclusions (what). A pass trims the working sets of background programs and, when the power helper
//! is there, has it flush and purge Windows' memory lists. Every technique is temporary. Nothing here stops a service,
//! ends or suspends a process, or changes a Windows setting; none of that belongs in this module.
//!
//! Two tiers: with a ready helper (performance.memory_helper()) the helper does the whole pass system-wide; otherwise
//! PlayOut's own PowerShell worker trims what this user may trim. Passes never overlap, time out, and never run while
//! the PC goes to sleep or PlayOut quits. Nothing runs before start() (a --mock run never starts it).
//!
//! Whatever cannot be read fails safe: without the process list, the running game's processes or the window in front
//! (and its process in the list) nothing is trimmed (an automatic pass is skipped, the button says why). All of it,
//! and the setting, is read after the helper has answered, right before the trim.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::api::Unsubscribe;
use playout_shared::memory::{
    MemoryPassReason, MemoryPassResult, MemoryPassSteps, MemoryStatus, MemoryStep, MemoryStepState,
    MemorySystemTier, MemoryTier,
};
use playout_shared::types::{PlayOutEvent, PlayOutEventName, Settings};
use tokio::sync::oneshot;

use super::exclusions::{trim_targets, TrimContext};
use super::planner::{
    pass_ended, pass_skipped, plan_pass, session_ended, session_started, standby_purge_below_mb,
    PassOutcome, PlannerInput, PlannerState, INITIAL_PLANNER_STATE, PASS_TIMEOUT_MS, SAMPLE_MS,
};
use super::trim_cs::TrimCounts;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::process_monitor::{ProcessInfo, PROCESS_LIST_REUSE_MS};
use crate::launcher::types::LauncherService;
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};
use crate::native_host::native_ops::NativeOps;
use crate::overlay::suite::OverlaySuiteLibrary;
use crate::performance::helper::protocol::{HelperMemoryBusyError, MemoryTrimOptions};
use crate::performance::service::MemoryHelper;
use crate::store::settings_store::SettingsStore;
use crate::system::perf::{sample_memory, MemorySample};

/// Windows moves trimmed pages to its lists a moment after the trim: available memory is read after this.
pub const SETTLE_MS: i64 = 1_000;
/// How long dispose() waits for a running pass.
const DISPOSE_WAIT_MS: i64 = 2_000;
/// The pass after a game's start is tried again this often while the game's processes are not known yet.
const SESSION_RETRIES: u32 = 2;

/// The helper may take this long for its cleanup; with reading the processes before it, that stays inside
/// PASS_TIMEOUT_MS.
pub const HELPER_TIMEOUT_MS: i64 = PASS_TIMEOUT_MS - 20_000;
/// A helper that fails later than this is not replaced by PlayOut's own trim: it may have started its cleanup after
/// all, and what was read about the processes and the window in front is no longer fresh.
pub const HELPER_FALLBACK_WITHIN_MS: i64 = 5_000;

pub fn game_unknown_message() -> String {
    t_main("mainPerformance.memory.gameUnknown", None)
}
pub fn foreground_unknown_message() -> String {
    t_main("mainPerformance.memory.foregroundUnknown", None)
}
pub fn helper_busy_message() -> String {
    t_main("mainPerformance.memory.helperBusy", None)
}
pub fn still_finishing_message() -> String {
    t_main("mainPerformance.memory.stillFinishing", None)
}
pub fn pass_timeout_message() -> String {
    t_main("mainPerformance.memory.passTimeout", None)
}
pub fn not_running_message() -> String {
    t_main("mainPerformance.memory.notRunning", None)
}

/// What `set_interval` calls at every tick.
pub type MemoryIntervalFn = Arc<dyn Fn() + Send + Sync>;
/// What `set_timeout` calls once.
pub type MemoryTimeoutFn = Box<dyn FnOnce() + Send>;

/// A timer of [`MemoryIo`] (TS: the `unknown` handle of setInterval / setTimeout).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MemoryTimer(pub u64);

/// The level of a line the service logs ([`MemoryIo::on_log`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryLogLevel {
    Debug,
    Info,
    Warn,
}

// PORT-NOTE: an object of functions and values in TypeScript, overridden field by field (`io?: Partial<MemoryIo>`);
// here a trait. The real one is [`DefaultMemoryIo`]; something that replaces part of it wraps one.
#[async_trait]
pub trait MemoryIo: Send + Sync {
    /// Available and total physical memory now (system/perf.rs).
    fn memory(&self) -> MemorySample;
    /// Unix milliseconds.
    fn now(&self) -> i64;
    async fn sleep(&self, ms: i64);
    fn set_interval(&self, f: MemoryIntervalFn, ms: i64) -> MemoryTimer;
    fn clear_interval(&self, handle: MemoryTimer);
    fn set_timeout(&self, f: MemoryTimeoutFn, ms: i64) -> MemoryTimer;
    fn clear_timeout(&self, handle: MemoryTimer);
    /// PlayOut's main process, the process that started it, and Windows' folder.
    fn pid(&self) -> u32;
    fn parent_pid(&self) -> u32;
    fn windows_dir(&self) -> String;
    /// Every line the service logs, after it went to the logger.
    // PORT-NOTE: added. The TS tests replaced the logger with mocks; `Logger` is a concrete type here, so the tests
    // hear the lines through this.
    fn on_log(&self, level: MemoryLogLevel, line: &str) {
        let _ = (level, line);
    }
}

/// The real [`MemoryIo`]: tokio timers, the system's memory counters, this process.
pub struct DefaultMemoryIo {
    next: AtomicU64,
    timers: Arc<Mutex<HashMap<u64, tokio::task::AbortHandle>>>,
    /// The runtime this was made in: a settings or session listener may set a timer from a thread outside it.
    made_in: Option<tokio::runtime::Handle>,
}

impl Default for DefaultMemoryIo {
    fn default() -> Self {
        Self::new()
    }
}

impl DefaultMemoryIo {
    pub fn new() -> Self {
        DefaultMemoryIo {
            next: AtomicU64::new(0),
            timers: Arc::default(),
            made_in: tokio::runtime::Handle::try_current().ok(),
        }
    }

    fn duration(ms: i64) -> Duration {
        Duration::from_millis(ms.max(0) as u64)
    }

    /// Runs `task` on the runtime this is called from, else on the one this was made in; without either the timer
    /// never fires (the service is made and started in the app's runtime).
    fn spawn(&self, task: impl FnOnce(u64) -> BoxFuture<'static, ()>) -> MemoryTimer {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let runtime = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.made_in.clone());
        match runtime {
            Some(runtime) => {
                // Registered before the task can end, so a timeout that fires at once still finds its entry.
                let mut timers = self.timers.lock();
                let handle = runtime.spawn(task(id));
                timers.insert(id, handle.abort_handle());
            }
            None => {
                tracing::warn!("memory: no async runtime to run a timer on");
            }
        }
        MemoryTimer(id)
    }

    fn clear(&self, handle: MemoryTimer) {
        if let Some(task) = self.timers.lock().remove(&handle.0) {
            task.abort();
        }
    }
}

impl Drop for DefaultMemoryIo {
    fn drop(&mut self) {
        for (_, task) in self.timers.lock().drain() {
            task.abort();
        }
    }
}

/// The id of the process that started this one; 0 when it cannot be read.
#[cfg(unix)]
fn own_parent_pid() -> u32 {
    std::os::unix::process::parent_id()
}

#[cfg(windows)]
#[allow(non_snake_case, clippy::upper_case_acronyms)]
fn own_parent_pid() -> u32 {
    // PORT-NOTE: Node's process.ppid. The standard library has no such call on Windows: the process snapshot
    // (toolhelp) lists every process with its parent.
    use std::ffi::c_void;

    #[repr(C)]
    struct PROCESSENTRY32W {
        dwSize: u32,
        cntUsage: u32,
        th32ProcessID: u32,
        th32DefaultHeapID: usize,
        th32ModuleID: u32,
        cntThreads: u32,
        th32ParentProcessID: u32,
        pcPriClassBase: i32,
        dwFlags: u32,
        szExeFile: [u16; 260],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut PROCESSENTRY32W) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut PROCESSENTRY32W) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    let own = std::process::id();
    // SAFETY: the snapshot handle is checked and closed; `entry` is a properly sized, zeroed PROCESSENTRY32W whose
    // dwSize is set as the API requires, and it is only read after a call reported success.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot as isize == -1 {
            return 0;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut parent = 0;
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more != 0 {
            if entry.th32ProcessID == own {
                parent = entry.th32ParentProcessID;
                break;
            }
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        parent
    }
}

#[cfg(not(any(unix, windows)))]
fn own_parent_pid() -> u32 {
    0
}

#[async_trait]
impl MemoryIo for DefaultMemoryIo {
    fn memory(&self) -> MemorySample {
        sample_memory()
    }

    fn now(&self) -> i64 {
        Utc::now().timestamp_millis()
    }

    async fn sleep(&self, ms: i64) {
        tokio::time::sleep(Self::duration(ms)).await;
    }

    fn set_interval(&self, f: MemoryIntervalFn, ms: i64) -> MemoryTimer {
        let every = Self::duration(ms);
        self.spawn(move |_id| {
            async move {
                loop {
                    tokio::time::sleep(every).await;
                    f();
                }
            }
            .boxed()
        })
    }

    fn clear_interval(&self, handle: MemoryTimer) {
        self.clear(handle);
    }

    fn set_timeout(&self, f: MemoryTimeoutFn, ms: i64) -> MemoryTimer {
        let after = Self::duration(ms);
        let timers = Arc::downgrade(&self.timers);
        self.spawn(move |id| {
            async move {
                tokio::time::sleep(after).await;
                if let Some(timers) = timers.upgrade() {
                    timers.lock().remove(&id);
                }
                f();
            }
            .boxed()
        })
    }

    fn clear_timeout(&self, handle: MemoryTimer) {
        self.clear(handle);
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn parent_pid(&self) -> u32 {
        own_parent_pid()
    }

    fn windows_dir(&self) -> String {
        // `process.env.SystemRoot || process.env.windir || 'C:\\Windows'`: an empty value counts as missing.
        ["SystemRoot", "windir"]
            .iter()
            .filter_map(|name| std::env::var(name).ok())
            .find(|value| !value.is_empty())
            .unwrap_or_else(|| "C:\\Windows".to_string())
    }
}

/// The settings as the service reads them (TS `{ get(), onChange(listener) }`); [`SettingsStore`] is one.
pub trait MemorySettings: Send + Sync {
    fn get(&self) -> Settings;
    fn on_change(&self, listener: Box<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl MemorySettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn on_change(&self, listener: Box<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, listener)
    }
}

/// The part of the event bus the service uses (TS `Pick<EventBus, 'emit' | 'on'>`); [`EventBus`] is one.
pub trait MemoryEvents: Send + Sync {
    fn emit(&self, event: PlayOutEvent);
    fn on(
        &self,
        event: PlayOutEventName,
        listener: Box<dyn Fn(&PlayOutEvent) + Send + Sync>,
    ) -> Unsubscribe;
}

impl MemoryEvents for EventBus {
    fn emit(&self, event: PlayOutEvent) {
        EventBus::emit(self, event)
    }

    fn on(
        &self,
        event: PlayOutEventName,
        listener: Box<dyn Fn(&PlayOutEvent) + Send + Sync>,
    ) -> Unsubscribe {
        EventBus::on(self, event, listener)
    }
}

/// The power helper's cleanup when it is ready (performance.memory_helper()), else None.
// PORT-NOTE: a failing question was caught and read as "no helper" in TS (`deps.helper().catch(() => null)`); here
// the function answers None itself.
pub type MemoryHelperFn =
    Arc<dyn Fn() -> BoxFuture<'static, Option<Arc<dyn MemoryHelper>>> + Send + Sync>;

/// performance.memory_tier(): what the UI says about the system-wide part.
pub type MemorySystemTierFn = Arc<dyn Fn() -> MemorySystemTier + Send + Sync>;

pub struct MemoryServiceDeps {
    pub settings: Arc<dyn MemorySettings>,
    pub events: Arc<dyn MemoryEvents>,
    pub log: Logger,
    /// `running()`, `game_processes()` and `processes()` (every running process: the launcher's process monitor)
    /// are used.
    pub launcher: Arc<dyn LauncherService>,
    pub library: Arc<dyn OverlaySuiteLibrary>,
    /// `foreground()` answers None when the window in front could not be read: no pass runs then.
    /// `trim_working_sets()` is the other call used.
    pub native: Arc<dyn NativeOps>,
    /// The power helper's cleanup when it is ready (performance.memory_helper()), else None.
    pub helper: MemoryHelperFn,
    /// performance.memory_tier(): what the UI says about the system-wide part.
    pub system_tier: MemorySystemTierFn,
    /// PlayOut's own image names besides playout.exe and electron.exe (the packaged exe's name).
    pub own_names: Option<Vec<String>>,
    pub io: Option<Arc<dyn MemoryIo>>,
}

fn error_text(err: &anyhow::Error) -> String {
    err.to_string()
}

/// "modifiedList done (1830 ms), standby skipped (memory is no longer low)" for the log line.
pub fn steps_text(steps: &MemoryPassSteps) -> String {
    // The steps in the order they ran, under the names they have in the result.
    let named: [(&str, Option<&MemoryStep>); 5] = [
        ("workingSets", Some(&steps.working_sets)),
        ("modifiedList", steps.modified_list.as_ref()),
        ("lowPriorityStandby", steps.low_priority_standby.as_ref()),
        ("standby", steps.standby.as_ref()),
        ("combine", steps.combine.as_ref()),
    ];
    named
        .iter()
        .filter_map(|(name, step)| {
            let s = (*step)?;
            let mut notes: Vec<String> = Vec::new();
            if let Some(detail) = s.detail.as_deref().filter(|detail| !detail.is_empty()) {
                notes.push(detail.to_string());
            }
            if let Some(ms) = s.ms {
                notes.push(format!("{ms} ms"));
            }
            let notes = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join(", "))
            };
            Some(format!("{name} {}{notes}", s.state.as_str()))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// One line per pass, at info level.
pub fn pass_log_line(r: &MemoryPassResult) -> String {
    let mut line = format!(
        "memory: {} pass ({}) freed {} MB ({} -> {} MB available), trimmed {}, skipped {}, denied {}; {}",
        r.reason.as_str(),
        r.tier.as_str(),
        r.freed_mb,
        r.before_available_mb,
        r.after_available_mb,
        r.trimmed,
        r.skipped,
        r.denied,
        steps_text(&r.steps)
    );
    if let Some(ms) = r.duration_ms {
        line.push_str(&format!("; took {ms} ms"));
    }
    if let Some(error) = r.error.as_deref().filter(|error| !error.is_empty()) {
        line.push_str(&format!("; {error}"));
    }
    line
}

/// What stopped a cleanup (the TS error classes CannotDecideError, NotRunningError and PassTimeoutError, and any
/// other Error), with its message.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CleanError {
    /// Something a pass must know to leave the right programs alone could not be read: nothing is trimmed.
    CannotDecide(String),
    /// The pass was stopped before it trimmed anything (sleep, quit, given up on, or the setting was turned off).
    NotRunning(String),
    PassTimeout(String),
    Other(String),
}

impl CleanError {
    fn message(&self) -> &str {
        match self {
            CleanError::CannotDecide(m)
            | CleanError::NotRunning(m)
            | CleanError::PassTimeout(m)
            | CleanError::Other(m) => m,
        }
    }
}

#[derive(Default)]
struct PassToken {
    /// Set when a pass is given up on: its cleanup, still running, must not start another trim.
    cancelled: AtomicBool,
    /// The cleanup got as far as asking for a trim: only then is it a pass for the planner's cooldowns.
    attempted: AtomicBool,
}

/// What a cleanup did, before it is measured.
struct Cleaned {
    tier: MemoryTier,
    counts: TrimCounts,
    steps: MemoryPassSteps,
    /// Processes the exclusions left alone.
    excluded: i64,
    /// How long the cleanup took where it ran, when that is known.
    duration_ms: Option<i64>,
}

/// What a pass decides from, read right before the trim.
struct PassContext {
    list: Vec<ProcessInfo>,
    ctx: TrimContext,
    created_before: i64,
}

type SharedPass = Shared<BoxFuture<'static, MemoryPassResult>>;

struct State {
    started: bool,
    stopped: bool,
    paused: bool,
    planner: PlannerState,
    current: Option<SharedPass>,
    /// The running pass is shown as running (a pass that ends up doing nothing is never shown).
    shown: bool,
    /// The cleanup of a pass that timed out, until it has really ended: no other pass starts meanwhile.
    draining: Option<u64>,
    drain_seq: u64,
    last: Option<MemoryPassResult>,
    sampler: Option<MemoryTimer>,
    session_timer: Option<MemoryTimer>,
    session_retries: u32,
    unsubs: Vec<Unsubscribe>,
    last_emitted: String,
}

struct Inner {
    deps: MemoryServiceDeps,
    io: Arc<dyn MemoryIo>,
    own_names: Vec<String>,
    st: Mutex<State>,
    /// Held while a status is read and sent, and while the timers follow the setting or a session.
    // PORT-NOTE: added. These were single steps on Node's one thread. Here a pass, the button and the listeners run
    // on several: without it a "running" status could reach the UI after the pass's result (and stay there), and two
    // settings changes at once could start two samplers. Re-entrant: a listener of the status may come back here.
    turn: ReentrantMutex<()>,
}

/// `new Date(ms).toISOString()`.
fn iso(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn status_json(status: &MemoryStatus) -> String {
    serde_json::to_string(status).unwrap_or_default()
}

/// What a panic carried, as text.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_string()
    }
}

impl Inner {
    fn log(&self, level: MemoryLogLevel, line: String) {
        match level {
            MemoryLogLevel::Debug => self.deps.log.debug(&line),
            MemoryLogLevel::Info => self.deps.log.info(&line),
            MemoryLogLevel::Warn => self.deps.log.warn(&line),
        }
        self.io.on_log(level, &line);
    }

    fn enabled(&self) -> bool {
        self.deps.settings.get().performance.memory.enabled
    }

    fn status(&self) -> MemoryStatus {
        // The setting and the tier are read outside the lock: they are the callers' code.
        let enabled = self.enabled();
        let system_wide = (self.deps.system_tier)();
        let st = self.st.lock();
        MemoryStatus {
            enabled,
            running: st.current.is_some() && st.shown,
            system_wide,
            last: st.last.clone(),
        }
    }

    fn emit(&self) -> MemoryStatus {
        let _turn = self.turn.lock();
        let s = self.status();
        self.st.lock().last_emitted = status_json(&s);
        self.deps.events.emit(PlayOutEvent::MemoryStatus(s.clone()));
        s
    }

    fn emit_if_changed(&self) {
        let _turn = self.turn.lock();
        let now = status_json(&self.status());
        if now != self.st.lock().last_emitted {
            self.emit();
        }
    }

    /// The pass is shown as running from here (it is about to trim).
    fn announce(&self) {
        {
            let mut st = self.st.lock();
            if st.shown || st.stopped {
                return;
            }
            st.shown = true;
        }
        self.emit();
    }

    async fn context(&self) -> Result<PassContext, CleanError> {
        let running = self.deps.launcher.running();
        // The list may be one read up to PROCESS_LIST_REUSE_MS ago: a process created since then is not in it, and a
        // pid in it may by now be another process. Both tiers leave everything created after this moment alone.
        let created_before = self.io.now() - PROCESS_LIST_REUSE_MS as i64;
        let game_processes = async {
            if running.is_some() {
                self.deps.launcher.game_processes().await
            } else {
                Ok(Vec::new())
            }
        };
        let (list, game, foreground) = futures::join!(
            self.deps.launcher.processes(),
            game_processes,
            self.deps.native.foreground()
        );
        let list = list.map_err(|err| CleanError::Other(error_text(&err)))?;
        let game = game.map_err(|err| CleanError::Other(error_text(&err)))?;
        if list.is_empty() {
            return Err(CleanError::Other(t_main(
                "mainPerformance.memory.processesUnreadable",
                None,
            )));
        }
        let game_dir = running
            .as_ref()
            .and_then(|running| self.deps.library.get_game(&running.game_id))
            .and_then(|game| game.install_dir)
            .filter(|dir| !dir.is_empty());
        // A running game whose processes are not known (it is still starting, or it is not tracked) could be trimmed
        // by mistake: nothing is, until they are.
        if running.is_some() && game.is_empty() {
            return Err(CleanError::CannotDecide(game_unknown_message()));
        }
        // The same for the window in front: foreground() answers None when its worker failed or timed out (likely
        // just when memory is short), and a game PlayOut does not track is protected by being in front and nothing
        // else.
        let front = match foreground.map(|window| window.pid) {
            Some(pid) if pid > 4 && pid <= i64::from(u32::MAX) => pid as u32,
            _ => return Err(CleanError::CannotDecide(foreground_unknown_message())),
        };
        // A window whose process is not in the list (it started after the list was read): which program that is, and
        // so which other processes are its own, is not known either.
        if !list.iter().any(|p| p.pid == front) {
            return Err(CleanError::CannotDecide(foreground_unknown_message()));
        }
        let ctx = TrimContext {
            own_pid: self.io.pid(),
            own_parent_pid: self.io.parent_pid(),
            own_names: self.own_names.clone(),
            game_running: running.is_some(),
            game_pids: game.iter().map(|p| p.pid).collect(),
            game_dir,
            foreground_pid: Some(front),
            windows_dir: self.io.windows_dir(),
        };
        Ok(PassContext {
            list,
            ctx,
            created_before,
        })
    }

    /// The cleanup itself; fails with what stopped it. Starts no trim once `token` is cancelled, nor (the button
    /// aside) once the setting is off.
    async fn clean(
        self: &Arc<Self>,
        reason: MemoryPassReason,
        token: &PassToken,
    ) -> Result<Cleaned, CleanError> {
        let halted = || -> bool {
            let (stopped, paused) = {
                let st = self.st.lock();
                (st.stopped, st.paused)
            };
            stopped
                || paused
                || token.cancelled.load(Ordering::SeqCst)
                || (reason != MemoryPassReason::Manual && !self.enabled())
        };
        // The helper first: asking may take seconds (it is found and connected to), and what a pass decides from (the
        // processes, the game, the window in front, the setting) must be read right before the trim, not before that.
        let helper = (self.deps.helper)().await;
        if halted() {
            return Err(CleanError::NotRunning(not_running_message()));
        }
        let PassContext {
            list,
            ctx,
            created_before,
        } = self.context().await?;
        let targets = trim_targets(&list, &ctx);
        if halted() {
            return Err(CleanError::NotRunning(not_running_message()));
        }
        token.attempted.store(true, Ordering::SeqCst);
        self.announce();
        let pids: Vec<i64> = targets.pids.iter().map(|&pid| i64::from(pid)).collect();
        let excluded = i64::from(targets.skipped);
        if let Some(helper) = helper {
            let asked_at = self.io.now();
            // The pass at a game's start never drops the whole standby cache (the game has just filled it with its
            // files); one for low memory at most once while memory stays low.
            let purge_below_mb = if reason == MemoryPassReason::Session {
                0.0
            } else {
                let planner = self.st.lock().planner;
                standby_purge_below_mb(
                    self.io.memory().total_mb,
                    (reason != MemoryPassReason::Manual).then_some(&planner),
                )
            };
            let options = MemoryTrimOptions {
                shell: targets.shell,
                // `as _`: whatever number types the protocol keeps them in.
                created_before: created_before as _,
                purge_below_mb: purge_below_mb as _,
            };
            match helper
                .memory_trim(&pids, &options, Some(HELPER_TIMEOUT_MS as u64))
                .await
            {
                Ok(r) => {
                    return Ok(Cleaned {
                        tier: MemoryTier::System,
                        counts: r.counts,
                        steps: r.steps,
                        excluded,
                        duration_ms: r.total_ms,
                    });
                }
                Err(err) => {
                    self.log(
                        MemoryLogLevel::Warn,
                        format!(
                            "memory: the power helper's cleanup failed: {}",
                            error_text(&err)
                        ),
                    );
                    // PORT-NOTE: TS kept `err` as the cause of each of these errors; only their messages are used.
                    if halted() {
                        return Err(CleanError::Other(not_running_message()));
                    }
                    // A cleanup is, or may be, running in the helper (it was busy, lost its cleanup or did not end it
                    // in time): trimming the same programs here as well would be a second pass on top of it.
                    if err.downcast_ref::<HelperMemoryBusyError>().is_some() {
                        return Err(CleanError::Other(helper_busy_message()));
                    }
                    // It failed late (it did not answer): it may have started, and what was read above is old by now.
                    if self.io.now() - asked_at > HELPER_FALLBACK_WITHIN_MS {
                        return Err(CleanError::Other(error_text(&err)));
                    }
                    // The helper refused at once or is not there: this user's own programs are still trimmed.
                }
            }
        }
        let counts = self
            .deps
            .native
            .trim_working_sets(&pids, targets.shell, created_before)
            .await
            .map_err(|err| CleanError::Other(error_text(&err)))?;
        // The trim is the whole cleanup of this tier, so its time is the pass's as well.
        Ok(Cleaned {
            tier: MemoryTier::User,
            counts,
            steps: MemoryPassSteps {
                working_sets: MemoryStep {
                    state: MemoryStepState::Done,
                    detail: None,
                    ms: counts.ms,
                },
                modified_list: None,
                low_priority_standby: None,
                standby: None,
                combine: None,
            },
            excluded,
            duration_ms: counts.ms,
        })
    }

    async fn pass(self: &Arc<Self>, reason: MemoryPassReason) -> MemoryPassResult {
        let before = self.io.memory().available_mb;
        let token = Arc::new(PassToken::default());
        let mut timer: Option<MemoryTimer> = None;
        // The cleanup of a pass that timed out has not ended yet: two never run at once.
        let draining = self.st.lock().draining.is_some();
        let outcome: Result<Cleaned, CleanError> = if draining {
            Err(CleanError::Other(still_finishing_message()))
        } else {
            // Its own task: when the timeout wins, the cleanup goes on (and its late failure is nobody's).
            let mut work = spawn_awaited({
                let inner = self.clone();
                let token = token.clone();
                async move { inner.clean(reason, &token).await }
            });
            let (timed_out, mut timeout) = oneshot::channel::<()>();
            timer = Some(self.io.set_timeout(
                Box::new(move || {
                    let _ = timed_out.send(());
                }),
                PASS_TIMEOUT_MS,
            ));
            let raced = tokio::select! {
                biased;
                joined = &mut work => Some(joined),
                // A timer dropped without firing is no timeout: the cleanup is waited for.
                Ok(()) = &mut timeout => None,
            };
            match raced {
                Some(Ok(Ok(done))) => {
                    self.io.sleep(SETTLE_MS).await;
                    Ok(done)
                }
                Some(Ok(Err(err))) => Err(err),
                Some(Err(join)) => Err(CleanError::Other(match join.try_into_panic() {
                    Ok(panic) => panic_text(panic.as_ref()),
                    Err(join) => join.to_string(),
                })),
                None => {
                    // Given up on, but possibly still inside a trim: it starts no further one, and no pass starts
                    // until it has really ended.
                    token.cancelled.store(true, Ordering::SeqCst);
                    let id = {
                        let mut st = self.st.lock();
                        st.drain_seq += 1;
                        st.draining = Some(st.drain_seq);
                        st.drain_seq
                    };
                    let inner = self.clone();
                    tokio::spawn(async move {
                        let _ = work.await;
                        let mut st = inner.st.lock();
                        if st.draining == Some(id) {
                            st.draining = None;
                        }
                    });
                    Err(CleanError::PassTimeout(pass_timeout_message()))
                }
            }
        };
        if let Some(timer) = timer {
            self.io.clear_timeout(timer);
        }
        let (done, failure) = match outcome {
            Ok(done) => (Some(done), None),
            Err(err) => (None, Some(err)),
        };
        let error: Option<String> = failure.as_ref().map(|err| err.message().to_string());
        // `error ? .. : ..` in TS: an error without a message counts as none.
        let has_error = error.as_deref().is_some_and(|error| !error.is_empty());
        let cannot_decide = matches!(failure, Some(CleanError::CannotDecide(_)));
        let not_running = matches!(failure, Some(CleanError::NotRunning(_)));
        let attempted = token.attempted.load(Ordering::SeqCst);

        let tier = done.as_ref().map_or(MemoryTier::User, |done| done.tier);
        let counts = done.as_ref().map(|done| done.counts).unwrap_or_default();
        let excluded = done.as_ref().map_or(0, |done| done.excluded);
        let duration_ms = done.as_ref().and_then(|done| done.duration_ms);
        let standby_purged = done.as_ref().is_some_and(|done| {
            done.steps
                .standby
                .as_ref()
                .is_some_and(|step| step.state == MemoryStepState::Done)
        });
        let steps = match done {
            Some(done) => done.steps,
            None => MemoryPassSteps {
                working_sets: MemoryStep {
                    state: if cannot_decide {
                        MemoryStepState::Skipped
                    } else {
                        MemoryStepState::Failed
                    },
                    detail: error.clone(),
                    ms: None,
                },
                modified_list: None,
                low_priority_standby: None,
                standby: None,
                combine: None,
            },
        };
        let after = self.io.memory().available_mb;
        let result = MemoryPassResult {
            at: iso(self.io.now()),
            reason,
            tier,
            before_available_mb: before,
            after_available_mb: after,
            freed_mb: if has_error {
                0.0
            } else {
                // `Math.max(0, after - before)`.
                let freed = after - before;
                if freed > 0.0 || freed.is_nan() {
                    freed
                } else {
                    0.0
                }
            },
            trimmed: counts.trimmed,
            skipped: excluded + counts.skipped + counts.gone,
            denied: counts.denied,
            steps,
            duration_ms,
            error: error.clone().filter(|_| has_error),
        };
        if !attempted && reason == MemoryPassReason::Manual {
            // The button did nothing (it could not decide, or no cleanup could start): the UI says why, but it was
            // not a pass, so the planner's cooldowns and the game's own pass are left as they were.
            self.st.lock().last = Some(result.clone());
            self.log(MemoryLogLevel::Warn, pass_log_line(&result));
            return result;
        }
        if !attempted && (cannot_decide || not_running) {
            // Nothing was done: not a pass (no cooldown, the last result stays, the UI is told nothing). A game's own
            // pass is tried again; one for low memory is not asked for again at every sample.
            self.log(
                MemoryLogLevel::Debug,
                format!(
                    "memory: {} pass skipped: {}",
                    reason.as_str(),
                    error.as_deref().unwrap_or_default()
                ),
            );
            let retry = cannot_decide
                && reason == MemoryPassReason::Session
                && self.st.lock().session_retries < SESSION_RETRIES
                && self.deps.launcher.running().is_some();
            if retry {
                self.st.lock().session_retries += 1;
                self.schedule_session();
            } else if reason == MemoryPassReason::Pressure {
                let now = self.io.now();
                let mut st = self.st.lock();
                st.planner = pass_skipped(st.planner, now);
            }
            return result;
        }
        {
            let now = self.io.now();
            let mut st = self.st.lock();
            st.planner = pass_ended(
                st.planner,
                now,
                result.freed_mb,
                Some(PassOutcome {
                    reason: Some(reason),
                    standby_purged: Some(standby_purged),
                }),
            );
            st.last = Some(result.clone());
        }
        self.log(
            if has_error {
                MemoryLogLevel::Warn
            } else {
                MemoryLogLevel::Info
            },
            pass_log_line(&result),
        );
        result
    }

    /// The result of a pass that broke (a bug in pass(), which reports its own failures in the result).
    fn broken_pass(&self, reason: MemoryPassReason, text: String) -> MemoryPassResult {
        self.log(MemoryLogLevel::Warn, format!("memory: {text}"));
        let mb = self.io.memory().available_mb;
        MemoryPassResult {
            at: iso(self.io.now()),
            reason,
            tier: MemoryTier::User,
            before_available_mb: mb,
            after_available_mb: mb,
            freed_mb: 0.0,
            trimmed: 0,
            skipped: 0,
            denied: 0,
            steps: MemoryPassSteps {
                working_sets: MemoryStep {
                    state: MemoryStepState::Failed,
                    detail: Some(text.clone()),
                    ms: None,
                },
                modified_list: None,
                low_priority_standby: None,
                standby: None,
                combine: None,
            },
            duration_ms: None,
            error: Some(text),
        }
    }

    /// Starts a pass unless one runs; the returned future never fails. The button's pass is shown as running at
    /// once; an automatic one only when it gets to trimming, so one that is skipped never reaches the UI.
    fn run(self: &Arc<Self>, reason: MemoryPassReason) -> SharedPass {
        let running = {
            // Held until the new pass is the current one: its task clears `current` under the same lock when it
            // ends, so it cannot end unseen.
            let mut st = self.st.lock();
            match st.current.clone() {
                Some(current) => current,
                None => {
                    st.shown = false;
                    let task = tokio::spawn({
                        let inner = self.clone();
                        async move {
                            let result = match catch_panic_async(inner.pass(reason)).await {
                                Ok(result) => result,
                                Err(panic) => inner.broken_pass(reason, panic_text(panic.as_ref())),
                            };
                            let stopped = {
                                let mut st = inner.st.lock();
                                st.current = None;
                                st.shown = false;
                                st.stopped
                            };
                            if !stopped {
                                inner.emit_if_changed();
                            }
                            result
                        }
                    });
                    let inner = self.clone();
                    let running: SharedPass = async move {
                        match task.await {
                            Ok(result) => result,
                            // The runtime is shutting down and took the task with it.
                            Err(join) => {
                                {
                                    let mut st = inner.st.lock();
                                    st.current = None;
                                    st.shown = false;
                                }
                                inner.broken_pass(reason, join.to_string())
                            }
                        }
                    }
                    .boxed()
                    .shared();
                    st.current = Some(running.clone());
                    running
                }
            }
        };
        if reason == MemoryPassReason::Manual {
            self.announce();
        }
        running
    }

    fn tick(self: &Arc<Self>) {
        {
            let st = self.st.lock();
            if !st.started || st.stopped {
                return;
            }
        }
        let m = self.io.memory();
        let now = self.io.now();
        let enabled = self.enabled();
        let decision = {
            let mut st = self.st.lock();
            let planned = plan_pass(
                st.planner,
                &PlannerInput {
                    now,
                    enabled,
                    paused: st.paused,
                    running: st.current.is_some() || st.draining.is_some(),
                    available_mb: m.available_mb,
                    total_mb: m.total_mb,
                },
            );
            st.planner = planned.state;
            planned.decision
        };
        if let Some(reason) = decision.reason() {
            // The pass runs on its own task; its result is in the status.
            drop(self.run(reason));
        }
    }

    fn schedule_session(self: &Arc<Self>) {
        let _turn = self.turn.lock();
        let now = self.io.now();
        let (old, due) = {
            let mut st = self.st.lock();
            st.planner = session_started(st.planner, now);
            (st.session_timer.take(), st.planner.session_due_at)
        };
        if let Some(old) = old {
            self.io.clear_timeout(old);
        }
        let wait = (due.unwrap_or(now) - now).max(0);
        let weak: Weak<Inner> = Arc::downgrade(self);
        let timer = self.io.set_timeout(
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.st.lock().session_timer = None;
                    inner.tick();
                }
            }),
            wait + 50,
        );
        self.st.lock().session_timer = Some(timer);
    }

    fn cancel_session(&self) {
        let _turn = self.turn.lock();
        let timer = {
            let mut st = self.st.lock();
            st.planner = session_ended(st.planner);
            st.session_timer.take()
        };
        if let Some(timer) = timer {
            self.io.clear_timeout(timer);
        }
    }

    /// The sampler runs only while the setting is on.
    fn sync(self: &Arc<Self>) {
        let _turn = self.turn.lock();
        let enabled = self.enabled();
        let (on, has_sampler) = {
            let st = self.st.lock();
            (st.started && !st.stopped && enabled, st.sampler.is_some())
        };
        if on && !has_sampler {
            let weak: Weak<Inner> = Arc::downgrade(self);
            let sampler = self.io.set_interval(
                Arc::new(move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.tick();
                    }
                }),
                SAMPLE_MS,
            );
            self.st.lock().sampler = Some(sampler);
        } else if !on && has_sampler {
            let sampler = self.st.lock().sampler.take();
            if let Some(sampler) = sampler {
                self.io.clear_interval(sampler);
            }
        }
        if !on {
            self.cancel_session();
        }
    }
}

pub struct MemoryService {
    inner: Arc<Inner>,
}

pub fn create_memory_service(deps: MemoryServiceDeps) -> MemoryService {
    let io: Arc<dyn MemoryIo> = deps
        .io
        .clone()
        .unwrap_or_else(|| Arc::new(DefaultMemoryIo::new()));
    // `basename(process.execPath)`: this program's own file name.
    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    // PORT-NOTE: 'electron' stays in the list as in TS (the development run's image name there): nothing PlayOut
    // ships is called that any more, and leaving a program of that name alone costs nothing.
    let own_names: Vec<String> = ["playout".to_string(), "electron".to_string(), exe_name]
        .into_iter()
        .chain(deps.own_names.clone().unwrap_or_default())
        .filter(|name| !name.is_empty())
        .collect();
    MemoryService {
        inner: Arc::new(Inner {
            deps,
            io,
            own_names,
            st: Mutex::new(State {
                started: false,
                stopped: false,
                paused: false,
                planner: INITIAL_PLANNER_STATE,
                current: None,
                shown: false,
                draining: None,
                drain_seq: 0,
                last: None,
                sampler: None,
                session_timer: None,
                session_retries: 0,
                unsubs: Vec::new(),
                last_emitted: String::new(),
            }),
            turn: ReentrantMutex::new(()),
        }),
    }
}

impl MemoryService {
    pub fn start(&self) {
        let inner = &self.inner;
        {
            let mut st = inner.st.lock();
            if st.started || st.stopped {
                return;
            }
            st.started = true;
        }
        let weak = || Arc::downgrade(inner);
        let unsubs: Vec<Unsubscribe> = vec![
            inner.deps.events.on(PlayOutEventName::SessionStarted, {
                let weak = weak();
                Box::new(move |_event: &PlayOutEvent| {
                    let Some(inner) = weak.upgrade() else { return };
                    if !inner.enabled() {
                        return;
                    }
                    inner.st.lock().session_retries = 0;
                    inner.schedule_session();
                })
            }),
            inner.deps.events.on(PlayOutEventName::SessionEnded, {
                let weak = weak();
                Box::new(move |_event: &PlayOutEvent| {
                    if let Some(inner) = weak.upgrade() {
                        inner.cancel_session();
                    }
                })
            }),
            // The helper was installed, updated or removed: the hint in Settings follows.
            inner.deps.events.on(PlayOutEventName::PerformanceStatus, {
                let weak = weak();
                Box::new(move |_event: &PlayOutEvent| {
                    if let Some(inner) = weak.upgrade() {
                        inner.emit_if_changed();
                    }
                })
            }),
            inner.deps.settings.on_change({
                let weak = weak();
                Box::new(move |_settings: &Settings| {
                    if let Some(inner) = weak.upgrade() {
                        inner.sync();
                        inner.emit_if_changed();
                    }
                })
            }),
        ];
        let leftover = {
            let mut st = inner.st.lock();
            if st.stopped {
                Some(unsubs)
            } else {
                st.unsubs = unsubs;
                None
            }
        };
        if let Some(unsubs) = leftover {
            // dispose() ran while the listeners were being added (another thread): they are taken off again.
            for off in unsubs {
                off();
            }
            return;
        }
        let first = status_json(&inner.status());
        inner.st.lock().last_emitted = first;
        inner.sync();
        // The helper is asked once, so Settings can say whether the system-wide part is there.
        if inner.enabled() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let inner = inner.clone();
                let log = inner.deps.log.clone();
                runtime.spawn(crate::main_process::log_panic(log, async move {
                    let _ = (inner.deps.helper)().await;
                    inner.emit_if_changed();
                }));
            }
        }
    }

    pub fn status(&self) -> MemoryStatus {
        self.inner.status()
    }

    /// Run a pass now (the button): the status with its result. Joins a pass that is already running.
    pub async fn free_now(&self) -> Result<MemoryStatus> {
        {
            let st = self.inner.st.lock();
            if !st.started || st.stopped || st.paused {
                return Err(anyhow!(not_running_message()));
            }
        }
        self.inner.run(MemoryPassReason::Manual).await;
        Ok(self.inner.status())
    }

    /// The PC goes to sleep: nothing runs until resume().
    pub fn suspend(&self) {
        self.inner.st.lock().paused = true;
    }

    pub fn resume(&self) {
        self.inner.st.lock().paused = false;
    }

    pub async fn dispose(&self) {
        let (unsubs, running) = {
            let mut st = self.inner.st.lock();
            if st.stopped {
                return;
            }
            st.stopped = true;
            (std::mem::take(&mut st.unsubs), st.current.clone())
        };
        for off in unsubs {
            off();
        }
        self.inner.sync();
        if let Some(running) = running {
            tokio::select! {
                _ = running => {}
                _ = self.inner.io.sleep(DISPOSE_WAIT_MS) => {}
            }
        }
    }
}
