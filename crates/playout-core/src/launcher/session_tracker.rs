// The session tracker: begins a play session when a game starts, polls the process list to see the game come up
// and go away again, measures the active time and ends the session.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::types::{Game, Settings, TrackingSpec, TrackingSpecMode};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use super::process_monitor::{
    find_by_names, find_descendants, find_under_dir, find_uwp, normalize_process_name, ProcessInfo,
    ProcessMonitor,
};
use super::types::{node_exit_code, ChildProcess, LaunchedOption, RunningGame, WindowController};
use crate::logger::Logger;
use crate::services::library_service::{ActiveSession, LibraryService};
use crate::store::settings_store::SettingsStore;

/// All times in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTiming {
    /// Interval between process polls.
    pub poll_ms: i64,
    /// Give up waiting for the game process to appear after this long.
    pub grace_ms: i64,
    /// The session ends this long after the last matching process disappeared.
    pub linger_ms: i64,
    /// A spawned process that exits within this window is treated as a launcher stub: the linger applies while we
    /// look for the process it handed off to. One that ran longer was the game itself and ends the session at once.
    pub stub_window_ms: i64,
    /// Consecutive failed polls after which the session is closed.
    pub max_poll_errors: u32,
    /// An emulator launch minimizes PlayOut once the emulator's window took the foreground (PlayOut lost the focus),
    /// or after this long at most.
    pub window_wait_ms: i64,
}

pub const DEFAULT_SESSION_TIMING: SessionTiming = SessionTiming {
    poll_ms: 3_000,
    grace_ms: 120_000,
    linger_ms: 8_000,
    stub_window_ms: 10_000,
    max_poll_errors: 5,
    window_wait_ms: 3_000,
};

impl Default for SessionTiming {
    fn default() -> Self {
        DEFAULT_SESSION_TIMING
    }
}

/// `Partial<SessionTiming>`: the timings a caller overrides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartialSessionTiming {
    pub poll_ms: Option<i64>,
    pub grace_ms: Option<i64>,
    pub linger_ms: Option<i64>,
    pub stub_window_ms: Option<i64>,
    pub max_poll_errors: Option<u32>,
    pub window_wait_ms: Option<i64>,
}

impl SessionTiming {
    /// `{ ...self, ...overrides }`.
    pub fn with(self, overrides: &PartialSessionTiming) -> SessionTiming {
        SessionTiming {
            poll_ms: overrides.poll_ms.unwrap_or(self.poll_ms),
            grace_ms: overrides.grace_ms.unwrap_or(self.grace_ms),
            linger_ms: overrides.linger_ms.unwrap_or(self.linger_ms),
            stub_window_ms: overrides.stub_window_ms.unwrap_or(self.stub_window_ms),
            max_poll_errors: overrides.max_poll_errors.unwrap_or(self.max_poll_errors),
            window_wait_ms: overrides.window_wait_ms.unwrap_or(self.window_wait_ms),
        }
    }
}

impl From<SessionTiming> for PartialSessionTiming {
    fn from(timing: SessionTiming) -> Self {
        PartialSessionTiming {
            poll_ms: Some(timing.poll_ms),
            grace_ms: Some(timing.grace_ms),
            linger_ms: Some(timing.linger_ms),
            stub_window_ms: Some(timing.stub_window_ms),
            max_poll_errors: Some(timing.max_poll_errors),
            window_wait_ms: Some(timing.window_wait_ms),
        }
    }
}

/// The library calls the tracker makes. `minutes` is the measured active time (poll gaps, sleep excluded); a
/// library that ignores it falls back to wall-clock time between the session's timestamps.
pub trait SessionLibrary: Send + Sync {
    fn begin_session(&self, game_id: &str) -> ActiveSession;
    /// An error is logged by the tracker; the session is closed all the same.
    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) -> anyhow::Result<()>;
}

/// What a library's `end_session` answered, whichever way it reports trouble.
trait EndOutcome {
    fn outcome(self) -> anyhow::Result<()>;
}

impl EndOutcome for () {
    fn outcome(self) -> anyhow::Result<()> {
        Ok(())
    }
}

impl<E: Into<anyhow::Error>> EndOutcome for Result<(), E> {
    fn outcome(self) -> anyhow::Result<()> {
        self.map_err(Into::into)
    }
}

impl SessionLibrary for LibraryService {
    fn begin_session(&self, game_id: &str) -> ActiveSession {
        LibraryService::begin_session(self, game_id)
    }

    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>) -> anyhow::Result<()> {
        LibraryService::end_session(self, active, minutes).outcome()
    }
}

/// The settings the tracker reads (TS: `{ get(): Settings }`).
pub trait SessionSettings: Send + Sync {
    fn get(&self) -> Settings;
}

impl SessionSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }
}

/// Playnite's sleep/hibernate rule (docs/research/electron-stack.md 7.4): a poll gap longer than this is not play
/// time.
pub const SLEEP_GAP_ALLOWANCE_MS: i64 = 30_000;

/// The spawned child is created shortly before tracking starts; a process older than this cannot be it.
const SPAWN_SKEW_MS: i64 = 5_000;

/// The time as epoch milliseconds (`Date.now()`).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[derive(Clone)]
pub struct SessionTrackerDeps {
    pub library: Arc<dyn SessionLibrary>,
    pub settings: Arc<dyn SessionSettings>,
    pub window: Arc<dyn WindowController>,
    pub monitor: Arc<dyn ProcessMonitor>,
    pub log: Logger,
    pub timing: Option<PartialSessionTiming>,
    /// PORT-NOTE: added. The TS tests replaced `Date.now()` (fake timers, a skewed clock); `None` = the system's.
    pub clock: Option<Clock>,
}

#[derive(Debug, Clone)]
pub struct TrackedLaunch {
    pub game: Game,
    /// The spawned process for exec / emulator launches; `None` for uri and uwp launches.
    pub child: Option<ChildProcess>,
    /// Pid of a process started without a ChildProcess handle (elevated start through UAC); used when `child` is
    /// absent.
    pub pid: Option<u32>,
    /// When the process was spawned (epoch ms); processes created before it cannot belong to the game.
    pub spawned_at: Option<i64>,
    /// Emulator commands flagged %RUNINBACKGROUND%: never minimize PlayOut for them.
    pub run_in_background: Option<bool>,
    /// Minimize PlayOut only once the game's window took the foreground (or after timing.window_wait_ms), the way a
    /// game started from Explorer comes up in front: minimizing while the game has no window yet hands the
    /// foreground to another program, and Windows then keeps the game's window behind it. Emulator launches set it.
    pub wait_for_window: Option<bool>,
    /// Directory watched when the spawned process hands off to another process and exits (install or emulator dir).
    pub handoff_dir: Option<PathBuf>,
    /// The launch option started and the program it ran (RunningGame.launch_option_id / launched_exe).
    pub launched: Option<LaunchedOption>,
}

impl TrackedLaunch {
    /// A launch of `game` with nothing else known (TS `{ game }`).
    pub fn new(game: Game) -> Self {
        TrackedLaunch {
            game,
            child: None,
            pid: None,
            spawned_at: None,
            run_in_background: None,
            wait_for_window: None,
            handoff_dir: None,
            launched: None,
        }
    }
}

/// A RunningGame plus what the tracker saw of it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrackedSession {
    pub game_id: String,
    pub started_at: String,
    /// Pid of the spawned process, for 'spawned' tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The launch option the session was started with ('default' = the game's own launch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_option_id: Option<String>,
    /// The program that launch started, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_exe: Option<String>,
    /// True once a matching process was observed.
    pub seen: bool,
}

impl From<TrackedSession> for RunningGame {
    fn from(session: TrackedSession) -> Self {
        RunningGame {
            game_id: session.game_id,
            started_at: session.started_at,
            pid: session.pid,
            launch_option_id: session.launch_option_id,
            launched_exe: session.launched_exe,
        }
    }
}

/// The options of [`SessionTracker::end`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndOptions {
    /// `Some(false)` leaves a window we minimized alone (another game follows). Default: restore.
    pub restore: Option<bool>,
    pub reason: Option<String>,
}

/// What one poll found out.
struct ProbeResult {
    running: bool,
    /// Short description of the matching processes for the log.
    detail: String,
}

impl ProbeResult {
    fn not_running() -> Self {
        ProbeResult {
            running: false,
            detail: String::new(),
        }
    }
}

struct Missing {
    polls: u32,
    since: i64,
}

struct Identity {
    name: String,
    created_at: Option<i64>,
}

struct Watch {
    /// Tells this watch from its successors: the tasks of an ended watch find another id (TS: `w.ended`).
    id: u64,
    session: ActiveSession,
    game: Game,
    mode: TrackingSpecMode,
    started_at: i64,
    seen: bool,
    last_seen_at: i64,
    /// When the previous poll ran; the gap to the next one is play time unless it spans a sleep.
    last_poll_at: i64,
    /// Measured active time: the sum of poll gaps that were short enough to be awake time.
    active_ms: i64,
    run_in_background: bool,
    wait_for_window: bool,
    /// The poll loop, the child's exit listener and the wait for the game's window (TS: `timer`, `windowTimer`,
    /// `onChildExit`).
    tasks: Vec<AbortHandle>,
    /// Cuts the wait between two polls short (TS: `clearTimeout(w.timer)` + `poll(w)`).
    wake: Arc<Notify>,
    poll_errors: u32,
    // 'spawned' only
    child: Option<ChildProcess>,
    pid: Option<u32>,
    spawned_at: i64,
    child_exited_at: Option<i64>,
    /// Pids of the spawned process and its descendants; dead ones stay for one extra poll so late orphans still
    /// link.
    tree: IndexSet<u32>,
    /// Pids of the tree not seen alive: how many polls they have been missing and since when.
    tree_missing: HashMap<u32, Missing>,
    /// Identity of each tree pid when first seen alive, so a reused pid is recognised as a different process.
    tree_identity: HashMap<u32, Identity>,
    tree_ever_seen: bool,
    handoff_dir: Option<PathBuf>,
    launched: Option<LaunchedOption>,
}

#[derive(Default)]
struct State {
    active: Option<Watch>,
    next_id: u64,
}

fn active_mut(state: &mut State, id: u64) -> Option<&mut Watch> {
    state.active.as_mut().filter(|w| w.id == id)
}

struct Inner {
    deps: SessionTrackerDeps,
    timing: SessionTiming,
    log: Logger,
    clock: Clock,
    state: Mutex<State>,
    /// True while PlayOut is minimized because of a session (survives a replacement launch).
    minimized_by_us: AtomicBool,
}

/// PORT-NOTE: the TS tracker ran on Node's one thread, with a timer per poll and the child's `'exit'` event. Here
/// each watch has one poll task (so two polls of a watch never overlap: an exit that arrives while a poll is under
/// way makes the next poll follow at once, where TS started a second poll chain beside the first), and the watch's
/// state sits behind a lock that is never held while the library, the settings or the window are called.
///
/// Cloning gives another handle on the same tracker. [`SessionTracker::start`] must be called inside a tokio
/// runtime.
#[derive(Clone)]
pub struct SessionTracker {
    inner: Arc<Inner>,
}

pub fn create_session_tracker(deps: SessionTrackerDeps) -> SessionTracker {
    SessionTracker::new(deps)
}

/// `Math.round(a / b)` for `b > 0`.
fn round_div(a: i64, b: i64) -> i64 {
    (2 * a + b).div_euclid(2 * b)
}

fn millis(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

impl SessionTracker {
    pub fn new(deps: SessionTrackerDeps) -> Self {
        let timing = match &deps.timing {
            Some(overrides) => DEFAULT_SESSION_TIMING.with(overrides),
            None => DEFAULT_SESSION_TIMING,
        };
        let clock: Clock = deps
            .clock
            .clone()
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
        SessionTracker {
            inner: Arc::new(Inner {
                log: deps.log.clone(),
                timing,
                clock,
                deps,
                state: Mutex::new(State::default()),
                minimized_by_us: AtomicBool::new(false),
            }),
        }
    }

    /// Begin a session for a game that was just started and watch it according to game.tracking.
    pub fn start(&self, launch: TrackedLaunch) -> ActiveSession {
        let inner = &self.inner;
        let trackable = inner.is_trackable(&launch);
        // Only one game at a time; a trackable successor keeps the window minimized and restores it when it ends.
        let previous = inner.state.lock().active.take();
        if let Some(previous) = previous {
            inner.end_watch(previous, "replaced by another launch", !trackable);
        }

        let TrackedLaunch {
            game,
            child,
            pid,
            spawned_at,
            run_in_background,
            wait_for_window,
            handoff_dir,
            launched,
        } = launch;
        // TS tested the folder for truthiness: an empty one is none.
        let handoff_dir = handoff_dir.filter(|dir| !dir.as_os_str().is_empty());
        let session = inner.deps.library.begin_session(&game.id);
        let now = inner.now();
        let id = {
            let mut state = inner.state.lock();
            state.next_id += 1;
            state.next_id
        };
        let pid = child.as_ref().and_then(ChildProcess::pid).or(pid);
        let mut w = Watch {
            id,
            session: session.clone(),
            mode: if trackable {
                game.tracking.mode()
            } else {
                TrackingSpecMode::None
            },
            game,
            started_at: now,
            seen: false,
            last_seen_at: now,
            last_poll_at: now,
            active_ms: 0,
            run_in_background: run_in_background.unwrap_or(false),
            wait_for_window: wait_for_window.unwrap_or(false),
            tasks: Vec::new(),
            wake: Arc::new(Notify::new()),
            poll_errors: 0,
            child,
            pid,
            spawned_at: spawned_at.unwrap_or(now),
            child_exited_at: None,
            tree: IndexSet::new(),
            tree_missing: HashMap::new(),
            tree_identity: HashMap::new(),
            tree_ever_seen: false,
            handoff_dir,
            launched,
        };

        if w.mode == TrackingSpecMode::None {
            inner.log.info(format!(
                "session for {} is not trackable; recording the launch only",
                w.game.title
            ));
            inner.end_watch(w, "not trackable", true);
            return session;
        }

        let mut exit_listener: Option<ChildProcess> = None;
        if w.mode == TrackingSpecMode::Spawned {
            if let Some(pid) = w.pid {
                w.tree.insert(pid);
            }
            if let Some(child) = w.child.clone() {
                if child.has_exited() {
                    let code = child
                        .exit_code()
                        .map_or_else(|| "null".to_string(), |c| node_exit_code(c).to_string());
                    inner.child_gone(
                        &mut w,
                        &format!("exited before tracking started (code {code})"),
                    );
                } else {
                    exit_listener = Some(child);
                }
            }
        }
        inner.log.info(format!(
            "tracking {} by {}",
            w.game.title,
            describe_tracking(&w.game.tracking, &w)
        ));
        let wake = w.wake.clone();
        let raced = inner.state.lock().active.replace(w);
        if let Some(raced) = raced {
            // Another thread started a game since the check above: only one game at a time.
            inner.end_watch(raced, "replaced by another launch", false);
        }

        let mut tasks = Vec::new();
        if let Some(child) = exit_listener {
            let inner = inner.clone();
            tasks.push(
                tokio::spawn(async move {
                    let exit = child.exited().await;
                    inner.on_child_exit(id, exit.code, exit.signal);
                })
                .abort_handle(),
            );
        }
        {
            let inner = inner.clone();
            tasks.push(tokio::spawn(async move { inner.poll_loop(id, wake).await }).abort_handle());
        }
        inner.adopt_tasks(id, tasks);
        session
    }

    pub fn current(&self) -> Option<TrackedSession> {
        let state = self.inner.state.lock();
        let w = state.active.as_ref()?;
        Some(TrackedSession {
            game_id: w.game.id.clone(),
            started_at: w.session.started_at.clone(),
            pid: w.pid,
            seen: w.seen,
            launch_option_id: w.launched.as_ref().map(|l| l.option_id.clone()),
            launched_exe: w
                .launched
                .as_ref()
                .and_then(|l| l.exe.clone())
                .filter(|exe| !exe.is_empty()),
        })
    }

    /// End the active session, if any. `restore: Some(false)` leaves a window we minimized alone (another game
    /// follows).
    pub fn end(&self, options: Option<EndOptions>) {
        let options = options.unwrap_or_default();
        let active = self.inner.state.lock().active.take();
        if let Some(w) = active {
            self.inner.end_watch(
                w,
                options.reason.as_deref().unwrap_or("ended on request"),
                options.restore.unwrap_or(true),
            );
        }
    }

    /// Bring PlayOut back if a session minimized it (used when a replacement launch fails).
    pub fn restore_window(&self) {
        self.inner.restore_window();
    }

    /// The live processes the active session counts as the game, from a fresh process list: what the launcher's
    /// `stop()` closes. Spawned games: the spawned process and its descendants (with the polls' pid-reuse checks)
    /// and processes under the hand-off dir; the other modes: the same matches as their probe. Empty without a
    /// session.
    pub async fn game_processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        let inner = &self.inner;
        let (id, mode, tracking, install_dir) = {
            let state = inner.state.lock();
            let Some(w) = state.active.as_ref() else {
                return Ok(Vec::new());
            };
            (
                w.id,
                w.mode,
                w.game.tracking.clone(),
                w.game.install_dir.clone(),
            )
        };
        if mode != TrackingSpecMode::Spawned {
            return match_processes(&*inner.deps.monitor, &tracking, install_dir.as_deref()).await;
        }
        let list = inner.deps.monitor.list(None).await?;
        let state = inner.state.lock();
        // PORT-NOTE: TS still looked at the ended watch's tree here; its caller (stop) drops the answer once the
        // session is over, so an ended session simply has no processes.
        let Some(w) = state.active.as_ref().filter(|w| w.id == id) else {
            return Ok(Vec::new());
        };
        // Read-only: the poll loop owns the tree bookkeeping, this only looks at it.
        let (mut matches, _) = inner.scan_tree(w, &list, inner.now(), false);
        if let Some(dir) = &w.handoff_dir {
            matches.extend(find_under_dir(&list, dir));
        }
        Ok(dedupe(matches))
    }

    /// End any session without touching the window and stop all timers (app quit).
    pub fn dispose(&self) {
        let active = self.inner.state.lock().active.take();
        if let Some(w) = active {
            self.inner.end_watch(w, "PlayOut is quitting", false);
        }
    }
}

// ---------------------------------------------------------------------------

impl Inner {
    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn restore_window(&self) {
        if !self.minimized_by_us.swap(false, Ordering::SeqCst) {
            return;
        }
        self.deps.window.restore();
    }

    fn window_visible(&self) -> bool {
        self.deps.window.is_visible()
    }

    fn is_trackable(&self, launch: &TrackedLaunch) -> bool {
        let mode = launch.game.tracking.mode();
        if mode == TrackingSpecMode::None {
            return false;
        }
        let pid = launch
            .child
            .as_ref()
            .and_then(ChildProcess::pid)
            .or(launch.pid)
            .filter(|pid| *pid != 0);
        if mode == TrackingSpecMode::Spawned && pid.is_none() {
            self.log.warn(format!(
                "{} uses 'spawned' tracking but no process was spawned; recording the launch only",
                launch.game.title
            ));
            return false;
        }
        true
    }

    /// The tasks of the watch `id`; a watch that ended in the meantime takes them down with it.
    fn adopt_tasks(&self, id: u64, tasks: Vec<AbortHandle>) {
        let mut state = self.state.lock();
        match active_mut(&mut state, id) {
            Some(w) => w.tasks.extend(tasks),
            None => {
                for task in tasks {
                    task.abort();
                }
            }
        }
    }

    /// The spawned child's `'exit'` event.
    fn on_child_exit(&self, id: u64, code: Option<i32>, signal: Option<String>) {
        let wake = {
            let mut state = self.state.lock();
            let Some(w) = active_mut(&mut state, id) else {
                return;
            };
            if w.child_exited_at.is_some() {
                return;
            }
            let how = match signal {
                Some(signal) => format!("killed by {signal}"),
                None => format!(
                    "exited with code {}",
                    code.map_or_else(|| "null".to_string(), |c| node_exit_code(c).to_string())
                ),
            };
            self.child_gone(w, &how);
            // The process lived until this moment: the linger counts from its exit, not from the last poll that
            // saw it (up to a poll interval earlier), which cut the time left to find what a stub handed off to.
            w.last_seen_at = w.child_exited_at.unwrap_or(w.last_seen_at);
            w.wake.clone()
        };
        wake.notify_one();
    }

    async fn poll_loop(self: Arc<Self>, id: u64, wake: Arc<Notify>) {
        loop {
            let Some(delay) = self.poll(id).await else {
                return;
            };
            tokio::select! {
                _ = tokio::time::sleep(millis(delay)) => {}
                _ = wake.notified() => {}
            }
        }
    }

    /// One probe of the watch `id`.
    async fn probe(&self, id: u64) -> anyhow::Result<ProbeResult> {
        let monitor = &self.deps.monitor;
        let (mode, tracking, install_dir) = {
            let state = self.state.lock();
            let Some(w) = state.active.as_ref().filter(|w| w.id == id) else {
                return Ok(ProbeResult::not_running());
            };
            (w.mode, w.game.tracking.clone(), w.game.install_dir.clone())
        };
        if mode != TrackingSpecMode::Spawned {
            let matches = match_processes(&**monitor, &tracking, install_dir.as_deref()).await?;
            return Ok(summarize(&matches));
        }

        // probeSpawned
        {
            let mut state = self.state.lock();
            let Some(w) = active_mut(&mut state, id) else {
                return Ok(ProbeResult::not_running());
            };
            if w.child_exited_at.is_none() {
                if let Some(pid) = w.pid {
                    if monitor.is_pid_alive(pid) {
                        return Ok(ProbeResult {
                            running: true,
                            detail: format!("pid {pid}"),
                        });
                    }
                }
                // The 'exit' event normally gets here first; the pid poll covers a child whose handle we lost.
                self.child_gone(w, "pid no longer alive");
            }
        }
        let list = monitor.list(None).await?;
        let mut state = self.state.lock();
        let Some(w) = active_mut(&mut state, id) else {
            return Ok(ProbeResult::not_running());
        };
        let tree = self.update_tree(w, &list);
        if !tree.is_empty() {
            w.tree_ever_seen = true;
            return Ok(summarize(&tree));
        }
        if let Some(dir) = &w.handoff_dir {
            let under = find_under_dir(&list, dir);
            if !under.is_empty() {
                return Ok(summarize(&under));
            }
        }
        Ok(ProbeResult::not_running())
    }

    /// Grow the tracked process tree from the live list and drop pids that have been gone for two polls. Windows
    /// hands a freed pid to the next process created, so a pid is never trusted on its own: one already observed
    /// dead (the exited child, a pid missing from an earlier poll) is only a parent-link anchor for late orphans,
    /// and a tree pid whose image name or creation time changed is a different process, dropped together with any
    /// children created after it took the pid.
    fn update_tree(&self, w: &mut Watch, list: &[ProcessInfo]) -> Vec<ProcessInfo> {
        let now = self.now();
        let (alive, foreign) = self.scan_tree(w, list, now, true);
        for p in &alive {
            w.tree.insert(p.pid);
            w.tree_identity.entry(p.pid).or_insert_with(|| Identity {
                name: normalize_process_name(&p.name),
                created_at: p.created_at,
            });
        }
        let alive_pids: HashSet<u32> = alive.iter().map(|p| p.pid).collect();
        let tree: Vec<u32> = w.tree.iter().copied().collect();
        for pid in tree {
            if foreign.contains_key(&pid) {
                w.tree.shift_remove(&pid);
                w.tree_missing.remove(&pid);
                w.tree_identity.remove(&pid);
                continue;
            }
            if alive_pids.contains(&pid) {
                w.tree_missing.remove(&pid);
                continue;
            }
            let (polls, since) = match w.tree_missing.get(&pid) {
                Some(missing) => (Some(missing.polls), Some(missing.since)),
                None => (None, None),
            };
            if polls.is_some_and(|polls| polls + 1 >= 2) {
                w.tree.shift_remove(&pid);
                w.tree_missing.remove(&pid);
                w.tree_identity.remove(&pid);
            } else {
                w.tree_missing.insert(
                    pid,
                    Missing {
                        polls: polls.unwrap_or(0) + 1,
                        since: since.unwrap_or(now),
                    },
                );
            }
        }
        alive
    }

    /// The live members of the tracked tree in `list` without changing the watch: `foreign` maps each tree pid now
    /// held by a different process to when the original process was last known to own it.
    fn scan_tree(
        &self,
        w: &Watch,
        list: &[ProcessInfo],
        now: i64,
        log_foreign: bool,
    ) -> (Vec<ProcessInfo>, HashMap<u32, i64>) {
        let mut foreign: HashMap<u32, i64> = HashMap::new();
        let by_pid: HashMap<u32, &ProcessInfo> = list.iter().map(|p| (p.pid, p)).collect();
        for &pid in &w.tree {
            let Some(p) = by_pid.get(&pid) else { continue };
            if self.is_foreign(w, pid, p) {
                let since = if Some(pid) == w.pid {
                    w.child_exited_at.unwrap_or(now)
                } else {
                    w.tree_missing.get(&pid).map_or(now, |m| m.since)
                };
                foreign.insert(pid, since);
                if log_foreign {
                    self.log.info(format!(
                        "{}: pid {pid} now belongs to {}; not part of the game",
                        w.game.title,
                        if p.name.is_empty() { "?" } else { &p.name }
                    ));
                }
            }
        }
        let min_created_at = w.spawned_at - SPAWN_SKEW_MS;
        let candidates: Vec<ProcessInfo> = list
            .iter()
            .filter(|p| {
                if foreign.contains_key(&p.pid) {
                    return false;
                }
                if p.created_at.is_some_and(|created| created < min_created_at) {
                    return false;
                }
                // A child of a reused pid is the game's orphan only when it was created while the original parent
                // lived.
                if let Some(taken_at) = p.parent_pid.and_then(|parent| foreign.get(&parent)) {
                    return p.created_at.is_some_and(|created| created < *taken_at);
                }
                true
            })
            .cloned()
            .collect();
        let mut dead: HashSet<u32> = w.tree_missing.keys().copied().collect();
        if let (Some(_), Some(pid)) = (w.child_exited_at, w.pid) {
            dead.insert(pid);
        }
        let roots: Vec<u32> = w
            .tree
            .iter()
            .copied()
            .filter(|pid| !foreign.contains_key(pid))
            .collect();
        (find_descendants(&candidates, roots, Some(&dead)), foreign)
    }

    /// True when the process now holding a tracked pid is not the one the tree knew under it.
    fn is_foreign(&self, w: &Watch, pid: u32, p: &ProcessInfo) -> bool {
        if Some(pid) == w.pid {
            // The spawned child: anything created after it exited, or before it was spawned, has a reused pid.
            let Some(created_at) = p.created_at else {
                return false;
            };
            if w.child_exited_at.is_some_and(|exited| created_at > exited) {
                return true;
            }
            return created_at < w.spawned_at - SPAWN_SKEW_MS;
        }
        let Some(known) = w.tree_identity.get(&pid) else {
            return false;
        };
        if !known.name.is_empty() && normalize_process_name(&p.name) != known.name {
            return true;
        }
        match (known.created_at, p.created_at) {
            (Some(known), Some(created)) => created != known,
            _ => false,
        }
    }

    fn child_gone(&self, w: &mut Watch, how: &str) {
        if w.child_exited_at.is_some() {
            return;
        }
        let exited_at = self.now();
        w.child_exited_at = Some(exited_at);
        let lifetime = exited_at - w.started_at;
        self.log.info(format!(
            "{}: spawned process {} {how} after {} s",
            w.game.title,
            w.pid
                .map_or_else(|| "undefined".to_string(), |pid| pid.to_string()),
            round_div(lifetime, 1000)
        ));
    }

    /// One poll; `Some(ms)` = poll again after that long, `None` = the watch ended.
    async fn poll(self: &Arc<Self>, id: u64) -> Option<i64> {
        let result = self.probe(id).await;

        let mut state = self.state.lock();
        let w = active_mut(&mut state, id)?;
        if let Err(err) = &result {
            w.poll_errors += 1;
            self.log.warn(format!(
                "process poll failed ({}/{}): {err}",
                w.poll_errors, self.timing.max_poll_errors
            ));
        }

        let now = self.now();
        self.credit_poll_gap(w, now);
        let mut end_reason: Option<&'static str> = None;
        let mut now_running: Option<String> = None;
        match &result {
            Err(_) => {
                if w.poll_errors >= self.timing.max_poll_errors {
                    end_reason = Some("process polling failed repeatedly");
                }
            }
            Ok(result) => {
                w.poll_errors = 0;
                if result.running {
                    w.last_seen_at = now;
                    if !w.seen {
                        w.seen = true;
                        now_running = Some(result.detail.clone());
                    }
                } else if w.seen {
                    if self.spawned_game_exited(w) || now - w.last_seen_at >= self.timing.linger_ms
                    {
                        end_reason = Some("game exited");
                    }
                } else if now - w.started_at >= self.timing.grace_ms {
                    self.log.warn(format!(
                        "{}: game process not seen within {} s",
                        w.game.title,
                        round_div(self.timing.grace_ms, 1000)
                    ));
                    end_reason = Some("game process not seen");
                }
            }
        }
        if let Some(reason) = end_reason {
            let w = state.active.take()?;
            drop(state);
            self.end_watch(w, reason, true);
            return None;
        }

        // While lingering, wake up exactly when the linger expires instead of a full poll interval later; the floor
        // keeps a short linger from turning into a busy loop against PowerShell.
        let mut delay = self.timing.poll_ms;
        if w.seen && result.as_ref().is_ok_and(|r| !r.running) {
            let floor = self.timing.poll_ms.min(250);
            delay = floor.max(
                self.timing
                    .poll_ms
                    .min(self.timing.linger_ms - (now - w.last_seen_at)),
            );
        }
        let running = now_running.map(|detail| {
            (
                detail,
                w.game.title.clone(),
                w.run_in_background,
                w.wait_for_window,
            )
        });
        drop(state);
        if let Some((detail, title, run_in_background, wait_for_window)) = running {
            self.mark_running(id, &title, &detail, run_in_background, wait_for_window);
        }
        Some(delay)
    }

    /// Play time is the sum of the gaps between polls. Timers do not run while Windows sleeps, so a gap much longer
    /// than the poll interval is the machine having been asleep or hibernating and is not credited (Playnite's
    /// rule, docs/research/electron-stack.md 7.4 step 3).
    fn credit_poll_gap(&self, w: &mut Watch, now: i64) {
        let gap = now - w.last_poll_at;
        w.last_poll_at = now;
        if gap < 0 {
            return;
        }
        if gap <= self.timing.poll_ms + SLEEP_GAP_ALLOWANCE_MS {
            w.active_ms += gap;
        } else {
            self.log.info(format!(
                "{}: ignoring a {} s gap between polls (sleep or hibernate)",
                w.game.title,
                round_div(gap, 1000)
            ));
        }
    }

    /// A spawned process that ran past the stub window and left no descendants was the game: no linger needed.
    fn spawned_game_exited(&self, w: &Watch) -> bool {
        if w.mode != TrackingSpecMode::Spawned || w.tree_ever_seen {
            return false;
        }
        match w.child_exited_at {
            Some(exited_at) => exited_at - w.started_at >= self.timing.stub_window_ms,
            None => false,
        }
    }

    /// The watch `id` was first seen running (its `seen` is already set): the log line and the window.
    fn mark_running(
        self: &Arc<Self>,
        id: u64,
        title: &str,
        detail: &str,
        run_in_background: bool,
        wait_for_window: bool,
    ) {
        self.log.info(format!("{title} is running ({detail})"));
        if run_in_background {
            return;
        }
        if !self.deps.settings.get().ui.minimize_while_playing {
            return;
        }
        if wait_for_window && self.window_focused() {
            // Polled: the game's window taking the foreground shows as PlayOut losing it.
            let until = self.now() + self.timing.window_wait_ms;
            let step = self.timing.window_wait_ms.min(100);
            let inner = self.clone();
            let task = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(millis(step)).await;
                    if !inner.is_active(id) {
                        return;
                    }
                    if inner.now() < until && inner.window_focused() {
                        continue;
                    }
                    inner.minimize_for(id);
                    return;
                }
            });
            self.adopt_tasks(id, vec![task.abort_handle()]);
            return;
        }
        self.minimize_for(id);
    }

    /// Minimize PlayOut for the watch `id`. The session can end on another thread meanwhile (never in TS, which has
    /// one): PlayOut must not stay minimized after it.
    fn minimize_for(&self, id: u64) {
        if !self.is_active(id) {
            return;
        }
        self.minimize_window();
        let over = self.state.lock().active.is_none();
        if over {
            self.restore_window();
        }
    }

    fn is_active(&self, id: u64) -> bool {
        self.state
            .lock()
            .active
            .as_ref()
            .is_some_and(|w| w.id == id)
    }

    fn window_focused(&self) -> bool {
        self.deps.window.is_focused().unwrap_or(false)
    }

    fn minimize_window(&self) {
        // Also covers a replacement launch after the user brought PlayOut back while the previous game ran.
        if !self.deps.window.is_minimized() {
            self.deps.window.minimize();
        }
        self.minimized_by_us.store(true, Ordering::SeqCst);
    }

    /// Close a watch that was already taken out of the state (TS `endWatch`; "taken out" is its `w.ended`).
    fn end_watch(&self, mut w: Watch, reason: &str, restore: bool) {
        // The poll loop may be the caller: an abort only takes effect at its next await, and it returns before one.
        for task in w.tasks.drain(..) {
            task.abort();
        }

        self.credit_poll_gap(&mut w, self.now());
        let minutes = round_div(w.active_ms, 60_000).max(0);
        self.log.info(format!(
            "session ended for {}: {reason} ({minutes} min, seen={})",
            w.game.title, w.seen
        ));
        if let Err(err) = self.deps.library.end_session(&w.session, Some(minutes)) {
            self.log.error(format!(
                "could not record the session for {}: {err}",
                w.game.title
            ));
        }
        if !restore {
            return;
        }
        // PlayOut takes the foreground back after a game, also when it stayed open (on another screen, or behind
        // the game): the controller only drives PlayOut while it is the active window.
        // Not a window closed to the tray during the game: that stays where the user put it.
        if !self.minimized_by_us.load(Ordering::SeqCst)
            && w.seen
            && !w.run_in_background
            && self.window_visible()
        {
            self.minimized_by_us.store(true, Ordering::SeqCst);
        }
        self.restore_window();
    }
}

/// The processes that count as the game in the modes matched against a process list (not 'spawned').
async fn match_processes(
    monitor: &dyn ProcessMonitor,
    tracking: &TrackingSpec,
    install_dir: Option<&str>,
) -> anyhow::Result<Vec<ProcessInfo>> {
    match tracking {
        TrackingSpec::InstallDir { install_dir } => {
            Ok(find_under_dir(&monitor.list(None).await?, install_dir))
        }
        TrackingSpec::Process { process_names } => Ok(find_by_names(
            &monitor.list_names(None).await?,
            process_names.as_slice(),
        )),
        TrackingSpec::Uwp {
            package_family_name,
        } => {
            let list = monitor.list(None).await?;
            let mut matches = find_uwp(&list, package_family_name);
            if let Some(dir) = install_dir.filter(|dir| !dir.is_empty()) {
                matches.extend(find_under_dir(&list, dir));
            }
            Ok(dedupe(matches))
        }
        TrackingSpec::Spawned | TrackingSpec::None => Ok(Vec::new()),
    }
}

fn summarize(matches: &[ProcessInfo]) -> ProbeResult {
    if matches.is_empty() {
        return ProbeResult::not_running();
    }
    let mut shown: Vec<String> = matches
        .iter()
        .take(3)
        .map(|p| {
            format!(
                "{} ({})",
                if p.name.is_empty() { "?" } else { &p.name },
                p.pid
            )
        })
        .collect();
    if matches.len() > 3 {
        shown.push(format!("+{} more", matches.len() - 3));
    }
    ProbeResult {
        running: true,
        detail: shown.join(", "),
    }
}

fn dedupe(list: Vec<ProcessInfo>) -> Vec<ProcessInfo> {
    let mut seen = HashSet::new();
    list.into_iter().filter(|p| seen.insert(p.pid)).collect()
}

fn describe_tracking(tracking: &TrackingSpec, w: &Watch) -> String {
    match tracking {
        TrackingSpec::InstallDir { install_dir } => format!("processes under {install_dir}"),
        TrackingSpec::Process { process_names } => {
            format!("process names {}", process_names.join(", "))
        }
        TrackingSpec::Uwp {
            package_family_name,
        } => format!("package {package_family_name}"),
        TrackingSpec::Spawned => format!(
            "spawned pid {}{}",
            w.pid
                .map_or_else(|| "undefined".to_string(), |pid| pid.to_string()),
            w.handoff_dir
                .as_ref()
                .map(|dir| format!(" (hand-off dir {})", dir.display()))
                .unwrap_or_default()
        ),
        TrackingSpec::None => "nothing".to_string(),
    }
}
