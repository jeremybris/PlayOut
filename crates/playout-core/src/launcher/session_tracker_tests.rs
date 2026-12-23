// PORT-NOTE: every test runs on tokio's paused clock (`start_paused`), and the tracker reads the time from a test
// clock that follows it. The TS tests ran most cases on real timers (and two on vitest's fake ones); the waits
// below are the same, only never at the mercy of the machine's load.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, PlayOutEvent, PlayOutEventName, SessionEndedPayload, SessionStartedPayload, Settings,
    TrackingSpec,
};
use regex::Regex;
use serde_json::json;

use super::process_monitor::{ProcessInfo, ProcessListOptions, ProcessMonitor};
use super::process_monitor_tests::{capturing_logger, LogCapture};
use super::session_tracker::{
    create_session_tracker, Clock, EndOptions, PartialSessionTiming, SessionLibrary,
    SessionSettings, SessionTiming, SessionTracker, SessionTrackerDeps, TrackedLaunch,
};
use super::types::{ChildProcess, WindowController};
use crate::events::EventBus;
use crate::services::library_service::ActiveSession;

const TIMING: SessionTiming = SessionTiming {
    poll_ms: 40,
    grace_ms: 300,
    linger_ms: 150,
    stub_window_ms: 10_000,
    max_poll_errors: 3,
    window_wait_ms: 300,
};

fn make_game(overrides: impl FnOnce(&mut Game)) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "installDir": "C:\\Games\\Portal 2",
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Games\\Portal 2" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("the test game is a valid Game");
    overrides(&mut game);
    game
}

fn portal() -> Game {
    make_game(|_| {})
}

fn exec_game(id: &str, file: &str) -> Game {
    make_game(|g| {
        g.id = id.to_string();
        g.launch = serde_json::from_value(json!({ "kind": "exec", "file": file, "args": [] }))
            .expect("an exec launch");
        g.tracking = TrackingSpec::Spawned;
    })
}

fn proc_(pid: u32) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid: Some(4),
        name: "game.exe".into(),
        path: None,
        session_id: 1,
        created_at: None,
    }
}

fn at_path(pid: u32, path: &str) -> ProcessInfo {
    ProcessInfo {
        path: Some(path.to_string()),
        ..proc_(pid)
    }
}

/// `Date.now()` for the tracker and the test: a fixed start plus tokio's (paused) clock plus a skew.
struct TestClock {
    start: tokio::time::Instant,
    offset: AtomicI64,
}

impl TestClock {
    fn now(&self) -> i64 {
        1_800_000_000_000
            + self.start.elapsed().as_millis() as i64
            + self.offset.load(Ordering::SeqCst)
    }

    /// Shift the clock forward without touching the timers, the way a sleep looks to a resumed process.
    fn advance(&self, ms: i64) {
        self.offset.fetch_add(ms, Ordering::SeqCst);
    }

    fn iso(&self) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(self.now())
            .expect("a valid time")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }
}

#[derive(Default)]
struct WindowState {
    minimized: AtomicBool,
    visible: AtomicBool,
    focused: AtomicBool,
    calls: Mutex<Vec<&'static str>>,
}

impl WindowController for WindowState {
    fn minimize(&self) {
        self.calls.lock().push("minimize");
        self.minimized.store(true, Ordering::SeqCst);
    }
    fn restore(&self) {
        self.calls.lock().push("restore");
        self.minimized.store(false, Ordering::SeqCst);
    }
    fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::SeqCst)
    }
    fn is_visible(&self) -> bool {
        self.visible.load(Ordering::SeqCst)
    }
    fn is_focused(&self) -> Option<bool> {
        Some(self.focused.load(Ordering::SeqCst))
    }
    fn focus(&self) {
        self.calls.lock().push("focus");
    }
}

struct MonitorState {
    clock: Arc<TestClock>,
    list: Mutex<Vec<ProcessInfo>>,
    names: Mutex<Vec<ProcessInfo>>,
    alive: Mutex<HashSet<u32>>,
    fail: AtomicBool,
    /// The clock's time of the last list() poll that returned a process.
    last_hit_at: AtomicI64,
}

#[async_trait]
impl ProcessMonitor for MonitorState {
    async fn list(&self, _options: Option<ProcessListOptions>) -> anyhow::Result<Vec<ProcessInfo>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(anyhow!("boom"));
        }
        let list = self.list.lock().clone();
        if !list.is_empty() {
            self.last_hit_at.store(self.clock.now(), Ordering::SeqCst);
        }
        Ok(list)
    }

    async fn list_names(
        &self,
        _options: Option<ProcessListOptions>,
    ) -> anyhow::Result<Vec<ProcessInfo>> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(anyhow!("boom"));
        }
        Ok(self.names.lock().clone())
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        self.alive.lock().contains(&pid)
    }

    fn dispose(&self) {}
}

struct TestLibrary {
    events: EventBus,
    clock: Arc<TestClock>,
    counter: AtomicU64,
}

impl SessionLibrary for TestLibrary {
    fn begin_session(&self, game_id: &str) -> ActiveSession {
        let started_at = self.clock.iso();
        self.events
            .emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: game_id.to_string(),
                started_at: started_at.clone(),
            }));
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        ActiveSession {
            session_id: format!("s{n}"),
            game_id: game_id.to_string(),
            started_at,
        }
    }

    fn end_session(
        &self,
        active: &ActiveSession,
        measured_minutes: Option<i64>,
    ) -> anyhow::Result<()> {
        let ended_at = self.clock.iso();
        // The tracker passes the measured active time; the wall-clock figure is only the fallback.
        let minutes = measured_minutes.unwrap_or_else(|| {
            let parse = |text: &str| {
                chrono::DateTime::parse_from_rfc3339(text)
                    .map(|t| t.timestamp_millis())
                    .unwrap_or(0)
            };
            ((parse(&ended_at) - parse(&active.started_at) + 30_000).div_euclid(60_000)).max(0)
        });
        self.events
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: active.game_id.clone(),
                started_at: active.started_at.clone(),
                ended_at,
                minutes,
            }));
        Ok(())
    }
}

struct TestSettings(Settings);

impl SessionSettings for TestSettings {
    fn get(&self) -> Settings {
        self.0.clone()
    }
}

#[derive(Default)]
struct HarnessOptions {
    minimize_while_playing: Option<bool>,
    timing: PartialSessionTiming,
}

struct Harness {
    tracker: SessionTracker,
    events: EventBus,
    started: Arc<Mutex<Vec<SessionStartedPayload>>>,
    ended: Arc<Mutex<Vec<SessionEndedPayload>>>,
    window: Arc<WindowState>,
    state: Arc<MonitorState>,
    clock: Arc<TestClock>,
    logs: LogCapture,
}

impl Harness {
    fn window_calls(&self) -> Vec<&'static str> {
        self.window.calls.lock().clone()
    }

    fn started(&self) -> Vec<SessionStartedPayload> {
        self.started.lock().clone()
    }

    fn ended(&self) -> Vec<SessionEndedPayload> {
        self.ended.lock().clone()
    }

    fn seen(&self) -> bool {
        self.tracker.current().is_some_and(|c| c.seen)
    }

    fn set_list(&self, list: Vec<ProcessInfo>) {
        *self.state.list.lock() = list;
    }

    fn set_names(&self, names: Vec<ProcessInfo>) {
        *self.state.names.lock() = names;
    }

    fn set_alive(&self, pids: &[u32]) {
        *self.state.alive.lock() = pids.iter().copied().collect();
    }

    fn logged(&self, pattern: &str) -> bool {
        let pattern = Regex::new(pattern).expect("a valid pattern");
        self.logs.logs().iter().any(|l| pattern.is_match(l))
    }

    fn start(&self, game: Game) -> ActiveSession {
        self.tracker.start(TrackedLaunch::new(game))
    }

    fn start_child(&self, game: Game, child: &ChildProcess) -> ActiveSession {
        self.tracker.start(TrackedLaunch {
            child: Some(child.clone()),
            ..TrackedLaunch::new(game)
        })
    }
}

impl Drop for Harness {
    /// The TS `afterEach`.
    fn drop(&mut self) {
        self.tracker.dispose();
    }
}

fn setup_with(options: HarnessOptions) -> Harness {
    let clock = Arc::new(TestClock {
        start: tokio::time::Instant::now(),
        offset: AtomicI64::new(0),
    });
    let events = EventBus::default();
    let started: Arc<Mutex<Vec<SessionStartedPayload>>> = Arc::default();
    let ended: Arc<Mutex<Vec<SessionEndedPayload>>> = Arc::default();
    {
        let started = started.clone();
        // The bus lives as long as the harness: the subscriptions are never removed.
        drop(events.on(PlayOutEventName::SessionStarted, move |event| {
            if let PlayOutEvent::SessionStarted(p) = event {
                started.lock().push(p.clone());
            }
        }));
        let ended = ended.clone();
        drop(events.on(PlayOutEventName::SessionEnded, move |event| {
            if let PlayOutEvent::SessionEnded(p) = event {
                ended.lock().push(p.clone());
            }
        }));
    }
    let library = Arc::new(TestLibrary {
        events: events.clone(),
        clock: clock.clone(),
        counter: AtomicU64::new(0),
    });
    let mut settings = default_settings();
    if let Some(minimize) = options.minimize_while_playing {
        settings.ui.minimize_while_playing = minimize;
    }
    let window = Arc::new(WindowState::default());
    window.visible.store(true, Ordering::SeqCst);
    let state = Arc::new(MonitorState {
        clock: clock.clone(),
        list: Mutex::new(Vec::new()),
        names: Mutex::new(Vec::new()),
        alive: Mutex::new(HashSet::new()),
        fail: AtomicBool::new(false),
        last_hit_at: AtomicI64::new(0),
    });
    let (log, logs) = capturing_logger("launcher");
    let tracker_clock: Clock = {
        let clock = clock.clone();
        Arc::new(move || clock.now())
    };
    let tracker = create_session_tracker(SessionTrackerDeps {
        library,
        settings: Arc::new(TestSettings(settings)),
        window: window.clone(),
        monitor: state.clone(),
        log,
        timing: Some(PartialSessionTiming::from(TIMING.with(&options.timing))),
        clock: Some(tracker_clock),
    });
    Harness {
        tracker,
        events,
        started,
        ended,
        window,
        state,
        clock,
        logs,
    }
}

fn setup() -> Harness {
    setup_with(HarnessOptions::default())
}

fn fake_child(pid: u32) -> ChildProcess {
    ChildProcess::new(Some(pid))
}

async fn sleep(ms: i64) {
    tokio::time::sleep(Duration::from_millis(ms as u64)).await;
}

async fn wait_until_for(h: &Harness, check: impl Fn() -> bool, timeout_ms: i64) {
    let deadline = h.clock.now() + timeout_ms;
    while !check() {
        assert!(h.clock.now() <= deadline, "timed out waiting for condition");
        sleep(10).await;
    }
}

async fn wait_until(h: &Harness, check: impl Fn() -> bool) {
    wait_until_for(h, check, 2000).await;
}

/// For the tests that assert how long something took: steps 1 ms at a time and returns with the clock at the moment
/// the condition became true.
async fn advance_until_for(check: impl Fn() -> bool, timeout_ms: i64) {
    let mut i = 0;
    while !check() {
        assert!(i < timeout_ms, "timed out waiting for condition");
        sleep(1).await;
        i += 1;
    }
}

async fn advance_until(check: impl Fn() -> bool) {
    advance_until_for(check, 5000).await;
}

// --- session tracker: directory, name and package tracking ---

#[tokio::test(start_paused = true)]
async fn waits_for_a_process_under_the_install_dir_minimizes_then_ends_8_s_scaled_after_it_is_gone()
{
    let h = setup();
    let session = h.start(portal());
    assert_eq!(
        h.started(),
        vec![SessionStartedPayload {
            game_id: "steam:620".into(),
            started_at: session.started_at.clone()
        }]
    );
    let current = h.tracker.current().expect("a running session");
    assert_eq!(current.game_id, "steam:620");
    assert_eq!(current.started_at, session.started_at);
    assert!(!current.seen);

    sleep(60).await;
    assert_eq!(h.window_calls(), Vec::<&str>::new());
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\bin\\portal2.exe")]);
    advance_until(|| h.seen()).await;
    assert_eq!(h.window_calls(), vec!["minimize"]);

    // Gone between two polls: the linger counts from the last poll that still saw the process.
    sleep(10).await;
    h.set_list(vec![]);
    advance_until(|| h.ended().len() == 1).await;
    let lingered = h.clock.now() - h.state.last_hit_at.load(Ordering::SeqCst);
    // The whole linger, and ended by the first poll after it ran out.
    assert!(lingered >= TIMING.linger_ms, "{lingered}");
    assert!(lingered < TIMING.linger_ms + TIMING.poll_ms, "{lingered}");
    let ended = h.ended();
    assert_eq!(ended[0].game_id, "steam:620");
    assert_eq!(ended[0].started_at, session.started_at);
    assert_eq!(ended[0].minutes, 0);
    assert_eq!(h.window_calls(), vec!["minimize", "restore"]);
    assert!(h.tracker.current().is_none());
}

#[tokio::test(start_paused = true)]
async fn ends_the_session_when_the_game_process_never_appears_within_the_grace_period() {
    let h = setup();
    let t0 = h.clock.now();
    h.start(portal());
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.clock.now() - t0 >= TIMING.grace_ms - 10);
    assert_eq!(h.window_calls(), Vec::<&str>::new());
    assert!(h.logged("game process not seen"));
}

#[tokio::test(start_paused = true)]
async fn matches_process_names_through_the_cheaper_names_list() {
    let h = setup();
    h.set_names(vec![ProcessInfo {
        name: "Portal2.EXE".into(),
        ..proc_(9)
    }]);
    h.start(make_game(|g| {
        g.tracking = TrackingSpec::Process {
            process_names: vec!["portal2".into(), "hl2.exe".into()],
        };
    }));
    wait_until(&h, || h.seen()).await;
    h.set_names(vec![ProcessInfo {
        name: "other.exe".into(),
        ..proc_(10)
    }]);
    wait_until(&h, || h.ended().len() == 1).await;
}

#[tokio::test(start_paused = true)]
async fn matches_packaged_apps_by_package_family_name_or_install_dir() {
    let h = setup();
    let game = make_game(|g| {
        g.id = "xbox:pkg".into();
        g.install_dir = Some("C:\\XboxGames\\Conker\\Content".into());
        g.tracking = TrackingSpec::Uwp {
            package_family_name: "Microsoft.WindowsNotepad_8wekyb3d8bbwe".into(),
        };
    });
    h.set_list(vec![ProcessInfo {
        name: "Notepad.exe".into(),
        ..at_path(
            7,
            "C:\\Program Files\\WindowsApps\\Microsoft.WindowsNotepad_11.2607.14.0_x64__8wekyb3d8bbwe\\Notepad\\Notepad.exe",
        )
    }]);
    h.start(game);
    wait_until(&h, || h.seen()).await;
    h.set_list(vec![ProcessInfo {
        name: "Game.exe".into(),
        ..at_path(8, "C:\\XboxGames\\Conker\\Content\\Game.exe")
    }]);
    sleep(TIMING.linger_ms + 100).await;
    assert_eq!(h.ended(), vec![]);
    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 1).await;
}

#[tokio::test(start_paused = true)]
async fn records_a_launch_only_for_untrackable_games() {
    let h = setup();
    h.start(make_game(|g| g.tracking = TrackingSpec::None));
    assert_eq!(h.started().len(), 1);
    assert_eq!(h.ended().len(), 1);
    assert!(h.tracker.current().is_none());
    assert_eq!(h.window_calls(), Vec::<&str>::new());
}

#[tokio::test(start_paused = true)]
async fn treats_spawned_without_a_child_as_untrackable() {
    let h = setup();
    h.start(make_game(|g| g.tracking = TrackingSpec::Spawned));
    assert_eq!(h.ended().len(), 1);
    assert!(h.logged("no process was spawned"));
}

#[tokio::test(start_paused = true)]
async fn only_brings_the_window_back_at_the_end_when_minimize_while_playing_is_off_and_never_for_a_background_command(
) {
    let h = setup_with(HarnessOptions {
        minimize_while_playing: Some(false),
        ..Default::default()
    });
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(portal());
    wait_until(&h, || h.seen()).await;
    assert_eq!(h.window_calls(), Vec::<&str>::new());
    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 1).await;
    // PlayOut takes the foreground back, so the controller drives it again.
    assert_eq!(h.window_calls(), vec!["restore"]);

    let g = setup();
    g.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    g.tracker.start(TrackedLaunch {
        run_in_background: Some(true),
        ..TrackedLaunch::new(portal())
    });
    wait_until(&g, || g.seen()).await;
    g.set_list(vec![]);
    wait_until(&g, || g.ended().len() == 1).await;
    assert_eq!(g.window_calls(), Vec::<&str>::new());

    // Closed to the tray during the game: it stays there.
    let t = setup_with(HarnessOptions {
        minimize_while_playing: Some(false),
        ..Default::default()
    });
    t.window.visible.store(false, Ordering::SeqCst);
    t.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    t.start(portal());
    wait_until(&t, || t.seen()).await;
    t.set_list(vec![]);
    wait_until(&t, || t.ended().len() == 1).await;
    assert_eq!(t.window_calls(), Vec::<&str>::new());
}

#[tokio::test(start_paused = true)]
async fn ends_a_running_session_when_another_trackable_game_starts_and_restores_the_window_once_at_the_end(
) {
    let h = setup();
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(portal());
    wait_until(&h, || h.seen()).await;
    assert_eq!(h.window_calls(), vec!["minimize"]);

    h.set_list(vec![at_path(600, "C:\\Games\\Half-Life\\hl.exe")]);
    let second = make_game(|g| {
        g.id = "steam:70".into();
        g.title = "Half-Life".into();
        g.tracking = TrackingSpec::InstallDir {
            install_dir: "C:\\Games\\Half-Life".into(),
        };
    });
    h.start(second);
    assert_eq!(h.ended().len(), 1);
    assert_eq!(h.ended()[0].game_id, "steam:620");
    assert_eq!(h.window_calls(), vec!["minimize"]);
    wait_until(&h, || h.seen()).await;
    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 2).await;
    assert_eq!(h.ended()[1].game_id, "steam:70");
    assert_eq!(h.window_calls(), vec!["minimize", "restore"]);
}

#[tokio::test(start_paused = true)]
async fn restores_the_window_when_an_untrackable_launch_replaces_a_running_game() {
    let h = setup();
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(portal());
    wait_until(&h, || h.seen()).await;
    h.start(make_game(|g| {
        g.id = "manual:x".into();
        g.tracking = TrackingSpec::None;
    }));
    let ids: Vec<String> = h.ended().into_iter().map(|e| e.game_id).collect();
    assert_eq!(ids, vec!["steam:620", "manual:x"]);
    assert_eq!(h.window_calls(), vec!["minimize", "restore"]);
}

#[tokio::test(start_paused = true)]
async fn closes_the_session_after_repeated_poll_failures() {
    let h = setup();
    h.state.fail.store(true, Ordering::SeqCst);
    h.start(portal());
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.logged("process polling failed repeatedly"));
}

#[tokio::test(start_paused = true)]
async fn end_and_dispose_close_the_session_dispose_leaves_the_window_alone() {
    let h = setup();
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(portal());
    wait_until(&h, || h.seen()).await;
    h.tracker.dispose();
    assert_eq!(h.ended().len(), 1);
    assert_eq!(h.window_calls(), vec!["minimize"]);
    assert!(h.tracker.current().is_none());

    let g = setup();
    g.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    g.start(portal());
    wait_until(&g, || g.seen()).await;
    g.tracker.end(Some(EndOptions {
        reason: Some("test".into()),
        ..Default::default()
    }));
    assert_eq!(g.window_calls(), vec!["minimize", "restore"]);
    g.tracker.end(None);
    assert_eq!(g.ended().len(), 1);
}

// --- session tracker: spawned processes ---

#[tokio::test(start_paused = true)]
async fn is_running_while_the_child_lives_follows_orphaned_descendants_after_it_exits_then_ends() {
    let h = setup();
    let child = fake_child(4242);
    h.set_alive(&[4242]);
    let game = exec_game("manual:a", "C:\\Games\\A\\a.exe");
    h.start_child(game, &child);
    wait_until(&h, || h.seen()).await;
    assert_eq!(h.tracker.current().and_then(|c| c.pid), Some(4242));
    assert_eq!(h.window_calls(), vec!["minimize"]);

    // The launcher exits but left the real game behind (parent pid = launcher).
    h.set_alive(&[]);
    h.set_list(vec![ProcessInfo {
        parent_pid: Some(4242),
        name: "real-game.exe".into(),
        ..at_path(5000, "C:\\Games\\A\\bin\\real-game.exe")
    }]);
    child.emit_exit(Some(0), None);
    sleep(TIMING.linger_ms + 100).await;
    assert_eq!(h.ended(), vec![]);
    assert!(h.logged("spawned process 4242 exited with code 0"));

    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 1).await;
    assert_eq!(h.window_calls(), vec!["minimize", "restore"]);
}

#[tokio::test(start_paused = true)]
async fn minimizes_for_an_emulator_only_once_its_window_took_the_foreground_or_after_the_wait() {
    let emulator_game = || {
        make_game(|g| {
            g.id = "rom:ps2:a".into();
            g.launch = serde_json::from_value(json!({
                "kind": "emulator",
                "systemId": "ps2",
                "romPath": "C:\\roms\\ps2\\a.chd"
            }))
            .expect("an emulator launch");
            g.tracking = TrackingSpec::Spawned;
        })
    };
    let wait_for_window = |game: Game, pid: u32| TrackedLaunch {
        child: Some(fake_child(pid)),
        wait_for_window: Some(true),
        ..TrackedLaunch::new(game)
    };
    // A long wait for this part, which is about the focus.
    let h = setup_with(HarnessOptions {
        timing: PartialSessionTiming {
            window_wait_ms: Some(60_000),
            ..Default::default()
        },
        ..Default::default()
    });
    h.window.focused.store(true, Ordering::SeqCst);
    h.set_alive(&[4300]);
    h.tracker.start(wait_for_window(emulator_game(), 4300));
    wait_until(&h, || h.seen()).await;
    // Running, but no window of its own yet: PlayOut stays in front so the emulator can take the foreground.
    sleep(120).await;
    assert_eq!(h.window_calls(), Vec::<&str>::new());
    // The emulator's window took the foreground (PlayOut lost the focus): now PlayOut minimizes.
    h.window.focused.store(false, Ordering::SeqCst);
    wait_until(&h, || h.window_calls().len() == 1).await;
    assert_eq!(h.window_calls(), vec!["minimize"]);

    // A window that never comes up: minimized after window_wait_ms anyway.
    let late = setup();
    late.window.focused.store(true, Ordering::SeqCst);
    late.set_alive(&[4301]);
    let started = late.clock.now();
    late.tracker.start(wait_for_window(emulator_game(), 4301));
    wait_until_for(&late, || late.window_calls().len() == 1, 3000).await;
    assert!(late.clock.now() - started >= TIMING.window_wait_ms - 20);

    // A session that ends while waiting never minimizes afterwards.
    let gone = setup();
    gone.window.focused.store(true, Ordering::SeqCst);
    gone.set_alive(&[4302]);
    gone.tracker.start(wait_for_window(emulator_game(), 4302));
    wait_until(&gone, || gone.seen()).await;
    gone.tracker.end(Some(EndOptions {
        restore: Some(false),
        ..Default::default()
    }));
    sleep(TIMING.window_wait_ms + 100).await;
    assert_eq!(gone.window_calls(), Vec::<&str>::new());

    // Without the flag (stores, Steam): minimized as soon as the game runs, focused or not.
    let store = setup();
    store.window.focused.store(true, Ordering::SeqCst);
    store.set_alive(&[4303]);
    store.start_child(
        make_game(|g| {
            g.id = "manual:b".into();
            g.tracking = TrackingSpec::Spawned;
        }),
        &fake_child(4303),
    );
    wait_until(&store, || store.seen()).await;
    assert_eq!(store.window_calls(), vec!["minimize"]);
}

#[tokio::test(start_paused = true)]
async fn watches_the_hand_off_directory_when_a_stub_exits_without_descendants() {
    let h = setup();
    let child = fake_child(4243);
    h.set_alive(&[4243]);
    let game = exec_game("manual:b", "C:\\Games\\B\\b.exe");
    h.tracker.start(TrackedLaunch {
        child: Some(child.clone()),
        handoff_dir: Some("C:\\Games\\B".into()),
        ..TrackedLaunch::new(game)
    });
    wait_until(&h, || h.seen()).await;
    h.set_alive(&[]);
    h.set_list(vec![ProcessInfo {
        parent_pid: Some(1),
        name: "b-real.exe".into(),
        ..at_path(5100, "C:\\Games\\B\\b-real.exe")
    }]);
    child.emit_exit(Some(0), None);
    sleep(TIMING.linger_ms + 100).await;
    assert_eq!(h.ended(), vec![]);
    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 1).await;
}

fn no_stub_window(linger_ms: Option<i64>) -> HarnessOptions {
    HarnessOptions {
        timing: PartialSessionTiming {
            stub_window_ms: Some(0),
            linger_ms,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn ends_at_once_when_a_long_running_child_exits_with_no_descendants() {
    let h = setup_with(no_stub_window(Some(2000)));
    let child = fake_child(4244);
    h.set_alive(&[4244]);
    h.start_child(exec_game("manual:c", "C:\\Games\\C\\c.exe"), &child);
    wait_until(&h, || h.seen()).await;
    h.set_alive(&[]);
    let t0 = h.clock.now();
    child.emit_exit(Some(0), None);
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.clock.now() - t0 < 500);
}

#[tokio::test(start_paused = true)]
async fn notices_a_vanished_pid_without_an_exit_event() {
    let h = setup_with(no_stub_window(None));
    let child = fake_child(4245);
    h.set_alive(&[4245]);
    h.start_child(exec_game("manual:d", "C:\\Games\\D\\d.exe"), &child);
    wait_until(&h, || h.seen()).await;
    h.set_alive(&[]);
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.logged("pid no longer alive"));
}

#[tokio::test(start_paused = true)]
async fn handles_a_child_that_already_exited_before_tracking_started() {
    let h = setup_with(no_stub_window(None));
    let child = fake_child(4246);
    child.emit_exit(Some(1), None);
    h.start_child(exec_game("manual:e", "C:\\Games\\E\\e.exe"), &child);
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.logged("exited before tracking started"));
}

/// Not in TS: Node hands out Windows exit codes unsigned, Rust signed.
#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn logs_a_crash_with_the_unsigned_exit_code() {
    let h = setup_with(no_stub_window(None));
    let child = fake_child(4247);
    h.set_alive(&[4247]);
    h.start_child(exec_game("manual:f", "C:\\Games\\F\\f.exe"), &child);
    wait_until(&h, || h.seen()).await;
    h.set_alive(&[]);
    child.emit_exit(Some(0xC000_0005_u32 as i32), None);
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.logged("spawned process 4247 exited with code 3221225477 after"));
}

// --- session tracker: reused pids ---

fn spawned_game(id: &str) -> Game {
    exec_game(id, "C:\\Games\\R\\r.exe")
}

#[tokio::test(start_paused = true)]
async fn does_not_mistake_an_unrelated_process_that_was_handed_the_stub_pid_for_the_game_nor_adopt_its_children(
) {
    let h = setup();
    let child = fake_child(4300);
    h.set_alive(&[4300]);
    h.start_child(spawned_game("manual:r1"), &child);
    advance_until(|| h.seen()).await;

    // The stub exits inside the stub window, most of a poll interval after the last poll saw it alive; before the
    // next poll Windows gives 4300 to RuntimeBroker, which has a child of its own. Both were created after the
    // stub died.
    sleep(TIMING.poll_ms - 10).await;
    h.set_alive(&[]);
    let future = h.clock.now() + 5_000;
    h.set_list(vec![
        ProcessInfo {
            parent_pid: Some(1),
            name: "RuntimeBroker.exe".into(),
            created_at: Some(future),
            ..proc_(4300)
        },
        ProcessInfo {
            parent_pid: Some(4300),
            name: "backgroundTaskHost.exe".into(),
            created_at: Some(future + 1),
            ..proc_(4301)
        },
    ]);
    let t0 = h.clock.now();
    child.emit_exit(Some(0), None);
    advance_until_for(|| h.ended().len() == 1, 3000).await;
    // Ended after the linger (nothing of the game was left), not kept open by the impostor: the whole linger,
    // counted from the exit and not from the last poll before it, and ended by the first poll after it ran out.
    let took = h.clock.now() - t0;
    assert!(took >= TIMING.linger_ms, "{took}");
    assert!(took < TIMING.linger_ms + TIMING.poll_ms, "{took}");
    assert!(h.logged(r"pid 4300 now belongs to RuntimeBroker\.exe"));
    assert_eq!(h.ended()[0].minutes, 0);
}

#[tokio::test(start_paused = true)]
async fn ends_at_once_when_a_long_running_child_exits_and_its_pid_is_reused_before_the_next_poll() {
    let h = setup_with(no_stub_window(Some(2000)));
    let child = fake_child(4310);
    h.set_alive(&[4310]);
    h.start_child(spawned_game("manual:r2"), &child);
    wait_until(&h, || h.seen()).await;
    h.set_alive(&[]);
    // No creation time (tasklist-style rows): the pid was observed dead, so it is never alive again regardless.
    h.set_list(vec![ProcessInfo {
        parent_pid: Some(1),
        name: "svchost.exe".into(),
        ..proc_(4310)
    }]);
    let t0 = h.clock.now();
    child.emit_exit(Some(0), None);
    wait_until(&h, || h.ended().len() == 1).await;
    assert!(h.clock.now() - t0 < 500);
}

#[tokio::test(start_paused = true)]
async fn drops_a_tracked_descendant_whose_pid_now_belongs_to_a_different_image() {
    let h = setup_with(no_stub_window(Some(150)));
    let child = fake_child(4320);
    h.set_alive(&[4320]);
    h.start_child(spawned_game("manual:r3"), &child);
    wait_until(&h, || h.seen()).await;
    // The launcher hands off to the real game and exits.
    h.set_alive(&[]);
    let birth = h.clock.now();
    h.set_list(vec![ProcessInfo {
        parent_pid: Some(4320),
        name: "real-game.exe".into(),
        created_at: Some(birth),
        ..proc_(4321)
    }]);
    child.emit_exit(Some(0), None);
    sleep(TIMING.poll_ms * 3).await;
    assert_eq!(h.ended(), vec![]);
    // The game quits and a service claims 4321 (same parent link by chance, different image and birth time).
    let takeover = h.clock.now() + 60_000;
    h.set_list(vec![
        ProcessInfo {
            parent_pid: Some(4320),
            name: "conhost.exe".into(),
            created_at: Some(takeover),
            ..proc_(4321)
        },
        ProcessInfo {
            parent_pid: Some(4321),
            name: "cmd.exe".into(),
            created_at: Some(takeover + 1),
            ..proc_(4322)
        },
    ]);
    wait_until_for(&h, || h.ended().len() == 1, 3000).await;
    assert!(h.logged(r"pid 4321 now belongs to conhost\.exe"));
}

// --- session tracker: play time ---

#[tokio::test(start_paused = true)]
async fn sums_the_poll_gaps_and_discards_a_gap_that_spans_a_sleep_or_hibernate() {
    let h = setup();
    h.set_list(vec![at_path(100, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(portal());
    wait_until(&h, || h.seen()).await;

    // Three awake gaps of 25 s (below poll_ms + 30 s) are play time: 75 s -> 1 min.
    for _ in 0..3 {
        h.clock.advance(25_000);
        sleep(TIMING.poll_ms * 3).await;
    }
    // The lid was closed for eight hours: timers did not run, the clock jumped, the gap is not play time.
    h.clock.advance(8 * 60 * 60_000);
    sleep(TIMING.poll_ms * 3).await;
    assert!(h.logged(r"ignoring a 288\d\d s gap between polls \(sleep or hibernate\)"));

    h.set_list(vec![]);
    wait_until(&h, || h.ended().len() == 1).await;
    // 75 s of awake gaps, not the 8 h the wall clock would say.
    assert_eq!(h.ended()[0].minutes, 1);
}

#[tokio::test(start_paused = true)]
async fn counts_time_from_the_launch_including_the_grace_phase_before_the_process_appears() {
    let h = setup_with(HarnessOptions {
        timing: PartialSessionTiming {
            grace_ms: Some(10 * 60_000),
            ..Default::default()
        },
        ..Default::default()
    });
    h.start(portal());
    sleep(TIMING.poll_ms * 2).await;
    h.clock.advance(20_000);
    sleep(TIMING.poll_ms * 2).await;
    h.clock.advance(20_000);
    sleep(TIMING.poll_ms * 2).await;
    h.set_list(vec![at_path(100, "C:\\Games\\Portal 2\\portal2.exe")]);
    wait_until(&h, || h.seen()).await;
    h.clock.advance(20_000);
    sleep(TIMING.poll_ms * 2).await;
    h.tracker.end(None);
    assert_eq!(h.ended()[0].minutes, 1);
}

// --- session tracker: event order ---

#[tokio::test(start_paused = true)]
async fn emits_session_started_before_session_ended_for_a_none_session() {
    let order: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let h = setup();
    {
        let order = order.clone();
        drop(h.events.on(PlayOutEventName::SessionStarted, move |_| {
            order.lock().push("started")
        }));
    }
    {
        let order = order.clone();
        drop(h.events.on(PlayOutEventName::SessionEnded, move |_| {
            order.lock().push("ended")
        }));
    }
    h.start(make_game(|g| g.tracking = TrackingSpec::None));
    assert_eq!(*order.lock(), vec!["started", "ended"]);
}

// --- session tracker: game_processes (what stop() closes) ---

#[tokio::test(start_paused = true)]
async fn is_empty_without_a_session_and_for_an_untracked_launch() {
    let h = setup();
    assert_eq!(h.tracker.game_processes().await.unwrap(), vec![]);
    h.set_list(vec![at_path(500, "C:\\Games\\Portal 2\\portal2.exe")]);
    h.start(make_game(|g| g.tracking = TrackingSpec::None));
    assert_eq!(h.tracker.game_processes().await.unwrap(), vec![]);
}

#[tokio::test(start_paused = true)]
async fn returns_the_install_dir_matches_of_the_running_session() {
    let h = setup();
    let inside = at_path(500, "C:\\Games\\Portal 2\\portal2.exe");
    h.set_list(vec![
        inside.clone(),
        at_path(501, "C:\\Games\\Portal 2 Mods\\mod.exe"),
    ]);
    h.start(portal());
    assert_eq!(h.tracker.game_processes().await.unwrap(), vec![inside]);
}

#[tokio::test(start_paused = true)]
async fn returns_the_spawned_process_its_descendants_and_the_hand_off_dir() {
    let h = setup();
    let game = make_game(|g| {
        g.id = "manual:a".into();
        g.tracking = TrackingSpec::Spawned;
    });
    let child = fake_child(700);
    h.set_alive(&[700]);
    let now = h.clock.now();
    let created = |p: ProcessInfo| ProcessInfo {
        created_at: Some(now),
        ..p
    };
    let root = created(ProcessInfo {
        name: "launcher.exe".into(),
        ..proc_(700)
    });
    let kid = created(ProcessInfo {
        parent_pid: Some(700),
        ..proc_(701)
    });
    let handoff = created(at_path(900, "C:\\Games\\B\\b.exe"));
    let stranger = created(ProcessInfo {
        name: "other.exe".into(),
        ..proc_(800)
    });
    h.set_list(vec![root, kid, handoff, stranger]);
    h.tracker.start(TrackedLaunch {
        child: Some(child),
        spawned_at: Some(now),
        handoff_dir: Some("C:\\Games\\B".into()),
        ..TrackedLaunch::new(game)
    });
    let found = h.tracker.game_processes().await.unwrap();
    let mut pids: Vec<u32> = found.iter().map(|p| p.pid).collect();
    pids.sort_unstable();
    assert_eq!(pids, vec![700, 701, 900]);
    wait_until(&h, || h.seen()).await;
}
