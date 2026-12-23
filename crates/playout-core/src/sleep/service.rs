//! Enhanced Sleep/Wake (docs/sleep-wake.md), ported from Winhanced: while a game runs, the game PlayOut last saw in
//! front is frozen when the PC goes to sleep or the screen locks (on Modern Standby PCs the power button locks the
//! screen and turns the display off before Windows reports sleep), and runs again once the PC is awake and unlocked.
//! PlayOut's own wake recovery (the controller reader, the power limits) already runs on every wake. The Windows
//! changes (wake_sources.rs) are made in one elevated step while the setting is on and undone when it is turned off.

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Number, Value};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::wake_sources::{
    apply_script, ledger_is_empty, merge_ledgers, read_ledger, remove_file, revert_script,
    write_ledger, WakeSourceLedger, APPLY_VERSION, EMPTY_LEDGER, POWER_RULES,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{ForegroundWindow, PauseResult};
use crate::overlay::overlay_logic::{
    anti_cheat_running, overlay_target, pausable, resume_settled, OverlayTarget,
};
use crate::overlay::pause_owners::OpChain;
use crate::overlay::suite::OverlaySuiteNative;

/// Anti-cheat services: a game running under one of them is never frozen (it could be flagged or kicked). The list is
/// shared with the overlay's pause (overlay_logic.rs).
pub use crate::overlay::overlay_logic::ANTI_CHEAT;

/// How often the game in front is noted while a game runs.
pub const WATCH_MS: u64 = 4_000;
/// After waking, the system settles (desktop, audio, drivers) before the game runs again.
pub const SETTLE_MS: u64 = 2_000;
/// The elevated step waits this long after start-up, so it never competes with PlayOut starting.
pub const APPLY_DELAY_MS: u64 = 20_000;
/// A resume still unanswered after THAW_TRIES tries is tried again this often, until it settles.
pub const THAW_SLOW_MS: u64 = 30_000;
/// Retries of a resume the native host did not answer at SETTLE_MS, before slowing down to THAW_SLOW_MS.
pub const THAW_TRIES: u32 = 10;
/// Quitting waits at most this long for the game to run again.
pub const DISPOSE_WAIT_MS: u64 = 5_000;

/// Number.MAX_SAFE_INTEGER.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
/// The exit code of an elevated step whose prompt the user declined (ERROR_CANCELLED).
const DECLINED: Option<i32> = Some(1223);

#[derive(Debug, Clone, PartialEq, Serialize)]
struct FrozenRecord {
    pid: i64,
    /// Start time (ms since 1601): only this very process is resumed.
    created: i64,
    program: String,
}

/// What PlayOut remembers about its Windows changes (userData/sleep/state.json).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
struct WindowsState {
    /// The elevated step ran and its ledger is current.
    applied: bool,
    /// The user declined the elevation prompt: not asked again until the setting is turned on again.
    declined: bool,
    /// The step's version (APPLY_VERSION) that ran: an older one runs again for what it lacked.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<Number>,
}

/// The part of the native host the service uses (the overlay suite's, whose pauses are shared with the overlay).
#[async_trait]
pub trait SleepWakeNative: Send + Sync {
    /// The window in front; `None` when there is none or it could not be read.
    async fn foreground(&self) -> Option<ForegroundWindow>;
    /// Pause (suspend) or resume a process; a resume passes the start time the pause reported.
    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult;
}

#[async_trait]
impl SleepWakeNative for OverlaySuiteNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        OverlaySuiteNative::foreground(self).await
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        OverlaySuiteNative::pause_process(self, pid, pause, created).await
    }
}

/// What a timer runs, once.
pub type SleepTimerFn = Box<dyn FnOnce() + Send>;
/// `setTimer(fn, ms)`.
pub type SetSleepTimerFn = Arc<dyn Fn(SleepTimerFn, u64) -> SleepTimer + Send + Sync>;

/// A timer that was set. Dropping it leaves it running.
pub struct SleepTimer {
    cancel: Box<dyn FnOnce() + Send>,
}

impl SleepTimer {
    pub fn new(cancel: impl FnOnce() + Send + 'static) -> Self {
        SleepTimer {
            cancel: Box::new(cancel),
        }
    }

    pub fn cancel(self) {
        (self.cancel)();
    }
}

fn cancel(timer: &mut Option<SleepTimer>) {
    if let Some(timer) = timer.take() {
        timer.cancel();
    }
}

pub struct SleepWakeDeps<N> {
    pub log: Logger,
    pub user_data: PathBuf,
    /// The setting (system.enhancedSleepWake).
    pub enabled: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A game PlayOut started is running.
    pub game_running: Arc<dyn Fn() -> bool + Send + Sync>,
    /// A [`SleepWakeNative`].
    pub native: N,
    /// PlayOut's own windows (never frozen).
    pub is_play_out_window: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Lower-case image names of the running processes, or `None` when unknown.
    pub running_images: Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<String>>> + Send + Sync>,
    /// 'locked' while the lock screen shows (the host's system idle state).
    pub idle_state: Arc<dyn Fn() -> String + Send + Sync>,
    /// Runs a PowerShell script elevated; its exit code (1223: declined).
    pub run_elevated_script: Arc<dyn Fn(&str) -> BoxFuture<'static, Option<i32>> + Send + Sync>,
    pub own_pid: Option<i64>,
    pub set_timer: Option<SetSleepTimerFn>,
}

#[derive(Default)]
struct State {
    watch_timer: Option<SleepTimer>,
    apply_timer: Option<SleepTimer>,
    thaw_timer: Option<SleepTimer>,
    last_game: Option<OverlayTarget>,
    frozen: Option<FrozenRecord>,
    disposed: bool,
    thaw_tries: u32,
    /// How often the PC was found awake and unlocked. A freeze asked for before the last of them is stale (its checks
    /// were still running when the PC woke up): it no longer freezes anything.
    awake_count: u64,
    last_enabled: Option<bool>,
}

struct Inner {
    deps: SleepWakeDeps<Arc<dyn SleepWakeNative>>,
    dir: PathBuf,
    frozen_file: PathBuf,
    ledger_file: PathBuf,
    /// An earlier ledger, set aside while the elevated step writes a new one.
    prior_file: PathBuf,
    state_file: PathBuf,
    own_pid: i64,
    /// The runtime the service was created on: a setting may change on a thread outside it.
    runtime: Option<Handle>,
    state: Mutex<State>,
    // One step at a time, in two separate queues: the game (freeze, thaw) never waits behind the Windows changes,
    // whose elevation prompt may stay unanswered for a long time.
    game_queue: OpChain,
    windows_queue: OpChain,
}

/// Cloning gives another handle on the same service.
#[derive(Clone)]
pub struct SleepWakeService {
    inner: Arc<Inner>,
}

pub fn create_sleep_wake_service<N: SleepWakeNative + 'static>(
    deps: SleepWakeDeps<N>,
) -> SleepWakeService {
    let dir = deps.user_data.join("sleep");
    SleepWakeService {
        inner: Arc::new(Inner {
            frozen_file: dir.join("frozen.json"),
            ledger_file: dir.join("wake-sources.json"),
            prior_file: dir.join("wake-sources.prior.json"),
            state_file: dir.join("state.json"),
            dir,
            own_pid: deps
                .own_pid
                .unwrap_or_else(|| i64::from(std::process::id())),
            runtime: Handle::try_current().ok(),
            state: Mutex::new(State::default()),
            game_queue: OpChain::new(),
            windows_queue: OpChain::new(),
            deps: SleepWakeDeps {
                log: deps.log,
                user_data: deps.user_data,
                enabled: deps.enabled,
                game_running: deps.game_running,
                native: Arc::new(deps.native),
                is_play_out_window: deps.is_play_out_window,
                running_images: deps.running_images,
                idle_state: deps.idle_state,
                run_elevated_script: deps.run_elevated_script,
                own_pid: deps.own_pid,
                set_timer: deps.set_timer,
            },
        }),
    }
}

/// `record.pid` / `record.created` where `Number.isSafeInteger` holds.
fn safe_integer(v: Option<&Value>) -> Option<i64> {
    let f = v?.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER).then_some(f as i64)
}

/// The exit code of a step, as the log lines write it (`code ?? 'none'`).
fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "none".to_string(), |c| c.to_string())
}

/// Waits for a step that was started. It runs whether this is awaited or not.
async fn finished(step: Option<JoinHandle<()>>) {
    if let Some(step) = step {
        let _ = step.await;
    }
}

impl Inner {
    /// Runs `task` in the background, at once (a JavaScript promise needs nobody to await it).
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) -> Option<JoinHandle<()>> {
        match Handle::try_current().ok().or_else(|| self.runtime.clone()) {
            Some(handle) => {
                Some(handle.spawn(crate::main_process::log_panic(self.deps.log.clone(), task)))
            }
            None => {
                self.deps
                    .log
                    .warn("sleep: no async runtime to run the step on");
                None
            }
        }
    }

    fn set_timer(&self, f: SleepTimerFn, ms: u64) -> SleepTimer {
        if let Some(set_timer) = &self.deps.set_timer {
            return set_timer(f, ms);
        }
        let task = self.spawn(async move {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            f();
        });
        SleepTimer::new(move || {
            if let Some(task) = task {
                task.abort();
            }
        })
    }

    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    // --- the game ---------------------------------------------------------------------------------------------------

    /// Notes the program in front when it is a game: full screen (borderless or exclusive), which is how PlayOut
    /// starts games. A chat or browser window in front is never taken for the game (it would be frozen on a lock).
    async fn note_game(&self) {
        let deps = &self.deps;
        if !(deps.enabled)() || !(deps.game_running)() {
            self.state.lock().last_game = None;
            return;
        }
        let Some(fg) = deps.native.foreground().await else {
            return;
        };
        if !(fg.fullscreen || fg.exclusive) {
            return;
        }
        let target = overlay_target(Some(&fg), None, |hwnd: &str| {
            (deps.is_play_out_window)(hwnd)
        });
        if pausable(target.as_ref(), self.own_pid) {
            self.state.lock().last_game = target;
        }
    }

    fn watch(self: &Arc<Self>) {
        let mut state = self.state.lock();
        cancel(&mut state.watch_timer);
        if state.disposed {
            return;
        }
        let me = self.clone();
        state.watch_timer = Some(self.set_timer(
            Box::new(move || {
                let next = me.clone();
                me.spawn(async move {
                    crate::main_process::finally(next.note_game(), || next.watch()).await;
                });
            }),
            WATCH_MS,
        ));
    }

    async fn save_frozen(&self, record: Option<&FrozenRecord>) -> anyhow::Result<()> {
        let Some(record) = record else {
            return remove_file(&self.frozen_file).await;
        };
        tokio::fs::create_dir_all(&self.dir).await?;
        tokio::fs::write(&self.frozen_file, serde_json::to_string(record)?).await?;
        Ok(())
    }

    /// Queues a freeze and starts it.
    fn freeze(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let asked = self.state.lock().awake_count;
        let me = self.clone();
        self.spawn(
            self.game_queue
                .run(async move { me.freeze_step(asked).await }),
        )
    }

    async fn freeze_step(&self, asked: u64) {
        let deps = &self.deps;
        let log = &deps.log;
        {
            let mut state = self.state.lock();
            // The PC woke up (unlocked) since this freeze was asked for: a pending thaw is left alone, nothing is
            // frozen.
            if state.awake_count != asked {
                return;
            }
            cancel(&mut state.thaw_timer);
            if state.frozen.is_some() || state.disposed {
                return;
            }
        }
        if !(deps.enabled)() || !(deps.game_running)() {
            return;
        }
        // The game in front right now, else the last one seen (the lock screen is in front once the screen locks).
        self.note_game().await;
        let Some(target) = self.state.lock().last_game.clone() else {
            return;
        };
        let program = &target.program;
        let Some(images) = (deps.running_images)().await else {
            // Unknown means an anti-cheat service may run: never freeze then.
            log.info(format!(
                "sleep: running programs unknown; {program} not frozen"
            ));
            return;
        };
        if let Some(guard) = anti_cheat_running(&images) {
            log.info(format!(
                "sleep: {program} runs with anti-cheat ({guard}); not frozen"
            ));
            return;
        }
        // The checks above take a while (the process list): Windows may have suspended PlayOut during them, and the
        // PC is awake again by now. Freezing the game then would only stall it until the thaw.
        let stale = self.state.lock().awake_count != asked;
        if stale {
            log.info(format!(
                "sleep: the PC is awake again; {program} not frozen"
            ));
            return;
        }
        let result = deps.native.pause_process(target.pid, true, None).await;
        // A refusal is final; anything else (the native host did not answer) may have frozen it all the same, so the
        // record is kept and the thaw covers it (start time 0: resumed without the check; a running process is
        // unaffected by a resume).
        let error = result.error.as_deref();
        if !result.ok && matches!(error, Some("access" | "gone" | "not a process")) {
            log.info(format!(
                "sleep: {program} could not be frozen ({})",
                error.unwrap_or("unknown")
            ));
            return;
        }
        let record = FrozenRecord {
            pid: target.pid,
            created: result.created.unwrap_or(0),
            program: program.clone(),
        };
        {
            let mut state = self.state.lock();
            state.frozen = Some(record.clone());
            state.thaw_tries = 0;
        }
        if let Err(err) = self.save_frozen(Some(&record)).await {
            log.warn_with("sleep: freeze record not saved", format!("{err:#}"));
        }
        log.info(if result.ok {
            format!("sleep: froze {program} ({})", target.pid)
        } else {
            format!(
                "sleep: {program} may be frozen ({}); resumed on wake",
                error.unwrap_or("no answer")
            )
        });
    }

    /// Queues a thaw and starts it.
    fn thaw(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let me = self.clone();
        self.spawn(self.game_queue.run(async move { me.thaw_step().await }))
    }

    async fn thaw_step(self: &Arc<Self>) {
        let log = &self.deps.log;
        let record = {
            let mut state = self.state.lock();
            cancel(&mut state.thaw_timer);
            state.frozen.clone()
        };
        let Some(record) = record else {
            return;
        };
        let program = &record.program;
        let result = self
            .deps
            .native
            .pause_process(record.pid, false, Some(record.created))
            .await;
        if !resume_settled(&result) {
            self.retry_thaw(&record, result.error.as_deref().unwrap_or("unknown"));
            return;
        }
        {
            let mut state = self.state.lock();
            state.frozen = None;
            state.thaw_tries = 0;
        }
        let _ = self.save_frozen(None).await;
        log.info(format!("sleep: resumed {program} ({})", record.pid));
    }

    /// A resume that did not settle. The record and frozen.json stay until it does, so the game is never frozen a
    /// second time over it and never forgotten.
    fn retry_thaw(self: &Arc<Self>, record: &FrozenRecord, error: &str) {
        let log = &self.deps.log;
        let program = &record.program;
        let mut state = self.state.lock();
        if state.disposed {
            log.warn(format!(
                "sleep: {program} could not be resumed; left to the next start"
            ));
            return;
        }
        state.thaw_tries = state.thaw_tries.saturating_add(1);
        let tries = state.thaw_tries;
        if tries < THAW_TRIES {
            log.warn(format!(
                "sleep: {program} could not be resumed ({error}); will retry"
            ));
        } else if tries == THAW_TRIES {
            log.warn(format!(
                "sleep: {program} ({}) is still frozen after {THAW_TRIES} tries ({error}); trying again every {} s",
                record.pid,
                THAW_SLOW_MS / 1000
            ));
        }
        // PORT-NOTE: a wake during the resume may have set a timer; it is replaced, so at most one is ever pending
        // (the original lost track of the first and let both run).
        cancel(&mut state.thaw_timer);
        state.thaw_timer = Some(self.thaw_timer(if tries < THAW_TRIES {
            SETTLE_MS
        } else {
            THAW_SLOW_MS
        }));
    }

    fn thaw_timer(self: &Arc<Self>, ms: u64) -> SleepTimer {
        let me = self.clone();
        self.set_timer(
            Box::new(move || {
                me.thaw();
            }),
            ms,
        )
    }

    /// Thaw once the PC is awake and unlocked, after the system settled. Scheduled even when nothing is frozen yet: a
    /// freeze still running when the PC woke is queued before the thaw, which then resumes it.
    fn thaw_when_ready(self: &Arc<Self>) {
        if (self.deps.idle_state)() == "locked" {
            return;
        }
        let mut state = self.state.lock();
        state.awake_count += 1;
        cancel(&mut state.thaw_timer);
        state.thaw_tries = 0;
        state.thaw_timer = Some(self.thaw_timer(SETTLE_MS));
    }

    /// A game left frozen by a crash runs again (only that very process: its start time matches).
    async fn thaw_left_frozen(self: &Arc<Self>) {
        let Ok(bytes) = tokio::fs::read(&self.frozen_file).await else {
            return;
        };
        let Ok(record) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else {
            return;
        };
        // PORT-NOTE: a file holding only `null` was an unhandled rejection in the original; here it is removed like
        // any other record that makes no sense.
        match (
            safe_integer(record.get("pid")),
            safe_integer(record.get("created")),
        ) {
            (Some(pid), Some(created)) => {
                let program = match record.get("program") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(program)) => program.clone(),
                    Some(other) => other.to_string(),
                };
                self.state.lock().frozen = Some(FrozenRecord {
                    pid,
                    created,
                    program,
                });
                finished(self.thaw()).await;
            }
            _ => {
                let _ = self.save_frozen(None).await;
            }
        }
    }

    // --- the Windows changes ----------------------------------------------------------------------------------------

    async fn read_state(&self) -> WindowsState {
        let Ok(bytes) = tokio::fs::read(&self.state_file).await else {
            return WindowsState::default();
        };
        match serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) {
            Err(_) | Ok(Value::Null) => WindowsState::default(),
            Ok(raw) => WindowsState {
                applied: raw.get("applied") == Some(&Value::Bool(true)),
                declined: raw.get("declined") == Some(&Value::Bool(true)),
                version: Some(
                    raw.get("version")
                        .and_then(Value::as_number)
                        .cloned()
                        .unwrap_or_else(|| Number::from(1)),
                ),
            },
        }
    }

    async fn write_state(&self, state: &WindowsState) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        tokio::fs::write(&self.state_file, serde_json::to_string(state)?).await?;
        Ok(())
    }

    /// Everything PlayOut changed: the ledger, with one set aside by a run that did not finish.
    async fn read_ledgers(&self) -> Option<WakeSourceLedger> {
        let (prior, current) = tokio::join!(
            read_ledger(&self.prior_file),
            read_ledger(&self.ledger_file)
        );
        match prior {
            Some(prior) => Some(merge_ledgers(&prior, current.as_ref())),
            None => current,
        }
    }

    /// Logs the error a Windows step ended with, if any.
    fn report(&self, result: anyhow::Result<()>) {
        if let Err(err) = result {
            self.deps
                .log
                .warn(format!("sleep: the Windows changes: {err:#}"));
        }
    }

    /// Takes the apply step's place in the queue; the step runs as the future is awaited.
    fn apply_windows(
        self: &Arc<Self>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        let me = self.clone();
        self.windows_queue
            .run(async move { me.apply_windows_step().await })
    }

    async fn apply_windows_step(&self) -> anyhow::Result<()> {
        let deps = &self.deps;
        let log = &deps.log;
        if self.disposed() || !(deps.enabled)() {
            return Ok(());
        }
        let state = self.read_state().await;
        let current = state
            .version
            .as_ref()
            .and_then(Number::as_f64)
            .is_some_and(|v| v == f64::from(APPLY_VERSION));
        if (state.applied && current) || state.declined {
            return Ok(());
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        // What an earlier run changed (an older version, a run cut short, or its state lost): the new run starts a
        // new ledger and would no longer see those devices as armed, so the earlier ledger is set aside first (it
        // survives a quit during the run) and merged back in afterwards.
        let prior = self
            .read_ledgers()
            .await
            .filter(|prior| !ledger_is_empty(prior));
        if let Some(prior) = &prior {
            write_ledger(&self.prior_file, Some(prior)).await?;
        }
        let script = apply_script(&self.ledger_file.to_string_lossy());
        let code = (deps.run_elevated_script)(&script).await;
        let mut ledger = read_ledger(&self.ledger_file).await;
        if let Some(prior) = &prior {
            // The earlier record holds the original values; a new run would only see PlayOut's own.
            let merged = merge_ledgers(prior, ledger.as_ref());
            write_ledger(&self.ledger_file, Some(&merged)).await?;
            write_ledger(&self.prior_file, None).await?;
            ledger = Some(merged);
        }
        if code == DECLINED {
            self.write_state(&WindowsState {
                declined: true,
                ..WindowsState::default()
            })
            .await?;
            log.info(
                "sleep: the Windows changes were declined; asked again when the setting is turned on",
            );
            return Ok(());
        }
        let l = match ledger {
            Some(ledger) if code == Some(0) => ledger,
            ledger => {
                // Not marked done: tried again at the next start (what it changed is in the ledger).
                log.warn(format!(
                    "sleep: the Windows changes failed (exit {}{})",
                    exit_text(code),
                    if ledger.is_some() { "" } else { ", no record" }
                ));
                return Ok(());
            }
        };
        self.write_state(&WindowsState {
            applied: true,
            declined: false,
            version: Some(Number::from(APPLY_VERSION)),
        })
        .await?;
        let mut changed: Vec<&str> = POWER_RULES
            .iter()
            .filter(|r| {
                l.power
                    .iter()
                    .any(|c| c.setting.to_lowercase() == r.setting)
            })
            .map(|r| r.name)
            .collect();
        if l.hibernation {
            changed.push("hibernation switched on");
        }
        if l.maintenance_wake.is_some() {
            changed.push("maintenance wake off");
        }
        log.info(format!(
            "sleep: wake disarmed for {} device(s); {}",
            l.devices.len(),
            if changed.is_empty() {
                "no power settings needed changing".to_string()
            } else {
                changed.join(", ")
            }
        ));
        Ok(())
    }

    /// Takes the undo step's place in the queue. `asked`: the user just turned the setting off (asked even after a
    /// declined prompt).
    fn revert_windows(
        self: &Arc<Self>,
        asked: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        let me = self.clone();
        self.windows_queue
            .run(async move { me.revert_windows_step(asked).await })
    }

    async fn revert_windows_step(&self, asked: bool) -> anyhow::Result<()> {
        let deps = &self.deps;
        let log = &deps.log;
        // Turned on again meanwhile: nothing to undo (and no prompt to undo what is then made again).
        if self.disposed() || (deps.enabled)() {
            return Ok(());
        }
        let ledger = self.read_ledgers().await;
        let state = self.read_state().await;
        if !state.applied && ledger.is_none() {
            if state.declined {
                self.write_state(&WindowsState::default()).await?;
            }
            return Ok(());
        }
        // A declined undo is not asked again at every start, only when the setting is turned off again.
        if state.declined && !asked {
            return Ok(());
        }
        let to_undo = ledger.unwrap_or(EMPTY_LEDGER);
        if !ledger_is_empty(&to_undo) {
            let code = (deps.run_elevated_script)(&revert_script(&to_undo)).await;
            if code == DECLINED {
                self.write_state(&WindowsState {
                    declined: true,
                    ..state
                })
                .await?;
                log.info(
                    "sleep: undoing the Windows changes was declined; asked again when the setting is turned off",
                );
                return Ok(());
            }
            if code != Some(0) {
                // Part may be undone: no longer counted as applied, so turning the setting on again makes the changes
                // again (the ledger keeps the original values); while it stays off, the undo is tried again at the
                // next start.
                self.write_state(&WindowsState::default()).await?;
                log.warn(format!(
                    "sleep: the Windows changes could not be undone (exit {}); tried again later",
                    exit_text(code)
                ));
                return Ok(());
            }
        }
        write_ledger(&self.ledger_file, None).await?;
        write_ledger(&self.prior_file, None).await?;
        self.write_state(&WindowsState::default()).await?;
        log.info("sleep: Windows changes undone");
        Ok(())
    }

    fn sync_windows(self: &Arc<Self>, initial: bool) {
        let on = (self.deps.enabled)();
        let changed = {
            let mut state = self.state.lock();
            let changed = state.last_enabled.is_some_and(|last| last != on);
            state.last_enabled = Some(on);
            // Another setting changed: a pending start-up step stays as it is.
            if on && !changed && !initial {
                return;
            }
            cancel(&mut state.apply_timer);
            if on && !changed {
                let me = self.clone();
                state.apply_timer = Some(self.set_timer(
                    Box::new(move || {
                        let step = me.apply_windows();
                        let reporter = me.clone();
                        me.spawn(async move { reporter.report(step.await) });
                    }),
                    APPLY_DELAY_MS,
                ));
                return;
            }
            changed
        };
        let me = self.clone();
        if on {
            // Turned on by the user: ask again even if a prompt was declined before.
            let ask_again = self.windows_queue.run({
                let me = self.clone();
                async move {
                    if me.read_state().await.declined {
                        me.write_state(&WindowsState::default()).await?;
                    }
                    anyhow::Ok(())
                }
            });
            self.spawn(async move {
                let result = match ask_again.await {
                    Ok(()) => me.apply_windows().await,
                    Err(err) => Err(err),
                };
                me.report(result);
            });
        } else if changed || initial {
            let step = self.revert_windows(changed);
            self.spawn(async move { me.report(step.await) });
            self.thaw();
        }
    }
}

impl SleepWakeService {
    /// Start: thaw a game a crash left frozen, watch games, and make the Windows changes (or undo them).
    pub fn start(&self) {
        let me = self.inner.clone();
        self.inner.spawn(async move { me.thaw_left_frozen().await });
        self.inner.watch();
        self.inner.sync_windows(true);
    }

    /// The PC is going to sleep, or the screen locked. The freeze starts with the call; the future waits for it.
    pub fn on_sleep(&self) -> impl Future<Output = ()> + Send + 'static {
        finished(self.inner.freeze())
    }

    /// The PC woke up. Noted with the call, not when the future is polled: a freeze still running must see it, and the
    /// order of the signals must stay the order of the calls.
    pub fn on_wake(&self) -> impl Future<Output = ()> + Send + 'static {
        self.inner.thaw_when_ready();
        std::future::ready(())
    }

    /// The screen unlocked. Noted with the call, as [`SleepWakeService::on_wake`].
    pub fn on_unlock(&self) -> impl Future<Output = ()> + Send + 'static {
        self.inner.thaw_when_ready();
        std::future::ready(())
    }

    /// The setting changed.
    pub fn sync(&self) {
        self.inner.sync_windows(false);
    }

    /// Quit: the game runs again; the Windows changes stay (they are the setting's, not the session's).
    pub async fn dispose(&self) {
        {
            let mut state = self.inner.state.lock();
            state.disposed = true;
            cancel(&mut state.watch_timer);
            cancel(&mut state.apply_timer);
            cancel(&mut state.thaw_timer);
        }
        // Never leave a game frozen behind PlayOut, but never hold the quit long either: frozen.json covers a game
        // still frozen then, and a Windows step waiting on its prompt finishes (or not) on its own.
        let thawed = self.inner.thaw();
        let done = async {
            finished(thawed).await;
            // Whatever was queued behind it meanwhile.
            self.inner.game_queue.run(async {}).await;
        };
        let _ = tokio::time::timeout(Duration::from_millis(DISPOSE_WAIT_MS), done).await;
    }
}
