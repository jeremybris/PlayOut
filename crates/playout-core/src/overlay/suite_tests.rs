//! Tests of suite.rs (suite.test.ts).
//!
//! PORT-NOTE: the TypeScript tests replaced the modules the suite imports with `vi.mock`; here the suite is created
//! over [`MockParts`], the same fakes handed in through `OverlaySuiteParts`. The original's mocks were shared by every
//! `setup()` of a test (so a count ran on across them); each `setup()` here has its own, and the counts asserted are
//! the ones of that suite.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApplyPowerProfileChoice, ApplyPowerProfileOptions, Unsubscribe};
use playout_shared::overlay::{
    DisplayMode, HomeButtonStatus, HomeButtonStatusReader, HomeButtonStatusReaderState,
    MediaAction, MediaSession, OverlayPadState, OverlayState, OverrideStatus, OverrideStatusState,
    PadInfo, PerformanceStatus,
};
use playout_shared::overlay_extras::{IntelGraphicsStatus, RtssStatus};
use playout_shared::types::{
    Game, GameUserPatch, LaunchResult, OverlayIngameNoticePayload, PerfSample, PlayOutEvent,
    SessionEndedPayload, SessionStartedPayload, StreamSession, StreamSessionState, SystemStatus,
};
use serde_json::json;

use super::extras::{
    OverlayExtrasDeps, OverlayExtrasPerformance, OverlayExtrasRtss, OverlayExtrasSystem,
};
use super::ingame::session::TryOpenOptions;
use super::overlay_logic::{ForegroundWindow, OverlayTarget, Rect, CLOSED_STATE};
use super::overlay_window::{CloseOptions, OverlayWindowDeps, PausedRecord};
use super::suite::*;
use crate::events::EventBus;
use crate::home_button::service::HomeButtonServiceDeps;
use crate::host::{BrowserWindow, WindowId};
use crate::intel::intel_graphics::{IntelFeature, IntelGraphics};
use crate::launcher::process_monitor::ProcessInfo;
use crate::launcher::types::{
    ChildProcess, GameProcess, LaunchOptions, LauncherService, RunningGame, TrackOptions,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{
    DisplayModes, HdrState, NativeOps, NativeOpsDeps, OsdResult, PauseResult, SetDisplayModeResult,
};
use crate::native_host::pad_reader::PadReaderDeps;
use crate::performance::memory::trim_cs::TrimCounts;
use crate::rtss::memory::RtssSnapshot;
use crate::rtss::service::GameFps;
use crate::store::settings_store::SettingsStore;

// --- the fakes -------------------------------------------------------------------------------------------------------

type PadListener = Arc<dyn Fn(&[PadInfo]) + Send + Sync>;

/// What the TypeScript test kept in `mocks`.
#[derive(Default)]
struct Mocks {
    touch_set: Mutex<Vec<bool>>,
    touch_dispose: AtomicUsize,
    touch_wiring: Mutex<Option<TouchSwipeWiring>>,
    intel_dispose: AtomicUsize,
    pads_start: AtomicUsize,
    pads_stop: AtomicUsize,
    pads_list: Mutex<Vec<PadInfo>>,
    pads_listeners: Mutex<Vec<(usize, PadListener)>>,
    pads_next: AtomicUsize,
    pad_deps: Mutex<Option<PadReaderDeps>>,
    ingame_wiring: Mutex<Option<IngameWiring>>,
    overlay_deps: Mutex<Option<OverlayWindowDeps>>,
    ingame_shown: AtomicBool,
    /// `tryOpen.mockImplementationOnce(async () => (mocks.ingame.shown = true))`.
    ingame_show_on_open: AtomicBool,
    ingame_ended: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    ingame_close: AtomicUsize,
    ingame_prewarm: Mutex<Vec<String>>,
    ingame_dispose: AtomicUsize,
    order: Mutex<Vec<&'static str>>,
    /// `foreground.mockResolvedValueOnce(..)`; empty: null.
    foreground: Mutex<VecDeque<ForegroundWindow>>,
    home_deps: Mutex<Option<HomeButtonServiceDeps>>,
    home_session_changed: AtomicUsize,
    set_display_mode: AtomicUsize,
    rtss_native: Mutex<Option<Arc<dyn NativeOps>>>,
    extras_deps: Mutex<Option<OverlayExtrasDeps>>,
    extras: Mutex<Option<Arc<MockExtras>>>,
    extras_start: AtomicUsize,
    extras_display_changed: AtomicUsize,
    memory: Mutex<Option<Arc<MockMemory>>>,
    memory_in_session: Mutex<Option<BoolFn>>,
    memory_own_names: Mutex<Vec<String>>,
    memory_native: Mutex<Option<Arc<dyn NativeOps>>>,
    memory_start: AtomicUsize,
    memory_suspend: AtomicUsize,
    memory_resume: AtomicUsize,
    overlay_create: AtomicUsize,
    overlay_open: AtomicUsize,
    overlay_close: Mutex<Vec<Option<CloseOptions>>>,
    overlay_toggle: AtomicUsize,
    /// `state.mockReturnValueOnce(..)`; empty: closed.
    overlay_state: Mutex<VecDeque<OverlayState>>,
    /// `monitor.mockReturnValueOnce(..)`; empty: null.
    overlay_monitor: Mutex<VecDeque<String>>,
    overlay_adopted: Mutex<Vec<PausedRecord>>,
}

fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::SeqCst)
}

fn bump(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::SeqCst);
}

fn unused<T>() -> anyhow::Result<T> {
    Err(anyhow::anyhow!("not used by these tests"))
}

struct FakeNative(Arc<Mocks>);

#[async_trait]
impl NativeOps for FakeNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        self.0.foreground.lock().pop_front()
    }

    async fn focus(&self, _hwnd: &str) -> bool {
        false
    }

    async fn restore(&self, _hwnd: &str) {}

    async fn display_modes(&self, _device: &str) -> anyhow::Result<DisplayModes> {
        Ok(DisplayModes {
            current: DisplayMode {
                width: 1920,
                height: 1200,
                hz: 60.0,
            },
            modes: Vec::new(),
        })
    }

    async fn set_display_mode(
        &self,
        _device: &str,
        _mode: &DisplayMode,
    ) -> anyhow::Result<SetDisplayModeResult> {
        bump(&self.0.set_display_mode);
        Ok(SetDisplayModeResult { ok: true, code: 0 })
    }

    async fn media_session(&self) -> Option<MediaSession> {
        None
    }

    async fn media_control(&self, _action: MediaAction) {}

    async fn pause_process(&self, _pid: i64, _pause: bool, _created: Option<i64>) -> PauseResult {
        PauseResult {
            ok: true,
            created: None,
            error: None,
        }
    }

    async fn rtss_snapshot(&self) -> Option<RtssSnapshot> {
        None
    }

    async fn rtss_osd(&self, _owner: &str, _text: Option<&str>) -> OsdResult {
        OsdResult {
            ok: false,
            slot: None,
            error: Some("missing".to_string()),
        }
    }

    async fn rtss_request_profile_update(&self) -> i64 {
        0
    }

    async fn hdr_state(&self, _device: &str) -> Option<HdrState> {
        None
    }

    async fn trim_working_sets(
        &self,
        _pids: &[i64],
        _shell: bool,
        _created_before: i64,
    ) -> anyhow::Result<TrimCounts> {
        unused()
    }

    fn dispose(&self) {
        self.0.order.lock().push("native");
    }
}

struct FakePads(Arc<Mocks>);

impl SuitePads for FakePads {
    fn start(&self) {
        bump(&self.0.pads_start);
    }

    fn stop(&self) {
        bump(&self.0.pads_stop);
    }

    fn pads(&self) -> Vec<PadInfo> {
        self.0.pads_list.lock().clone()
    }

    fn on_pads(&self, listener: PadListener) -> Unsubscribe {
        let id = self.0.pads_next.fetch_add(1, Ordering::SeqCst);
        self.0.pads_listeners.lock().push((id, listener));
        let mocks = self.0.clone();
        Box::new(move || {
            mocks
                .pads_listeners
                .lock()
                .retain(|(other, _)| *other != id)
        })
    }

    fn status(&self) -> HomeButtonStatusReader {
        HomeButtonStatusReader {
            state: HomeButtonStatusReaderState::Running,
            message: None,
        }
    }

    fn on_status(
        &self,
        _listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe {
        Box::new(|| {})
    }
}

struct FakeIngame(Arc<Mocks>);

#[async_trait]
impl SuiteIngame for FakeIngame {
    async fn try_open(
        &self,
        _target: &OverlayTarget,
        _fg: &ForegroundWindow,
        _options: TryOpenOptions,
    ) -> anyhow::Result<bool> {
        if self.0.ingame_show_on_open.swap(false, Ordering::SeqCst) {
            self.0.ingame_shown.store(true, Ordering::SeqCst);
        }
        Ok(true)
    }

    async fn close(&self) -> anyhow::Result<()> {
        bump(&self.0.ingame_close);
        Ok(())
    }

    fn active(&self) -> bool {
        self.0.ingame_shown.load(Ordering::SeqCst)
    }

    fn active_pid(&self) -> Option<i64> {
        Some(7)
    }

    fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe {
        *self.0.ingame_ended.lock() = Some(listener);
        Box::new(|| {})
    }

    fn prewarm(&self, game_id: &str) {
        self.0.ingame_prewarm.lock().push(game_id.to_string());
    }

    fn window(&self) -> Option<BrowserWindow> {
        None
    }

    fn dispose(&self) {
        bump(&self.0.ingame_dispose);
    }
}

struct FakeOverlay(Arc<Mocks>);

impl SuiteOverlayWindow for FakeOverlay {
    fn create(&self) {
        bump(&self.0.overlay_create);
    }

    fn open(&self) -> BoxFuture<'static, ()> {
        bump(&self.0.overlay_open);
        async {}.boxed()
    }

    fn close(&self, options: Option<CloseOptions>) -> BoxFuture<'static, ()> {
        self.0.overlay_close.lock().push(options);
        async {}.boxed()
    }

    fn toggle(&self) -> BoxFuture<'static, ()> {
        bump(&self.0.overlay_toggle);
        async {}.boxed()
    }

    fn state(&self) -> OverlayState {
        self.0
            .overlay_state
            .lock()
            .pop_front()
            .unwrap_or(CLOSED_STATE)
    }

    fn window(&self) -> Option<BrowserWindow> {
        None
    }

    fn release_pause(&self) -> BoxFuture<'static, ()> {
        async {}.boxed()
    }

    fn adopt_paused(&self, record: PausedRecord) -> BoxFuture<'static, ()> {
        self.0.overlay_adopted.lock().push(record);
        async {}.boxed()
    }

    fn while_running(&self, work: BoxFuture<'static, ()>) -> BoxFuture<'static, ()> {
        work
    }

    fn hwnd(&self) -> Option<String> {
        None
    }

    fn monitor(&self) -> Option<String> {
        self.0.overlay_monitor.lock().pop_front()
    }

    fn dispose(&self) {}
}

struct FakeHome(Arc<Mocks>);

impl SuiteHome for FakeHome {
    fn start(&self) {}

    fn status(&self) -> HomeButtonStatus {
        let off = OverrideStatus {
            state: OverrideStatusState::Off,
            message: None,
        };
        HomeButtonStatus {
            enabled: false,
            reader: HomeButtonStatusReader {
                state: HomeButtonStatusReaderState::Running,
                message: None,
            },
            pads: Vec::new(),
            steam: off.clone(),
            game_bar: off,
            clash: None,
        }
    }

    fn start_capture(&self) {}

    fn stop_capture(&self) {}

    fn session_changed(&self) {
        bump(&self.0.home_session_changed);
    }

    fn idle(&self) -> BoxFuture<'static, ()> {
        async {}.boxed()
    }

    fn dispose(&self) {}
}

struct FakeTouch(Arc<Mocks>);

impl SuiteTouchSwipe for FakeTouch {
    fn set(&self, wanted: bool) {
        self.0.touch_set.lock().push(wanted);
    }

    fn dispose(&self) {
        bump(&self.0.touch_dispose);
    }
}

struct MockPerformance;

#[async_trait]
impl SuitePerformance for MockPerformance {
    fn start(&self) {}

    async fn apply(
        &self,
        _profile: ApplyPowerProfileChoice,
        _for_game: Option<Option<&str>>,
        _options: Option<ApplyPowerProfileOptions>,
    ) -> anyhow::Result<PerformanceStatus> {
        unused()
    }

    async fn remove_helper(&self) -> anyhow::Result<PerformanceStatus> {
        unused()
    }

    async fn resume(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct MockMemory(Arc<Mocks>);

#[async_trait]
impl SuiteMemory for MockMemory {
    fn start(&self) {
        bump(&self.0.memory_start);
    }

    fn suspend(&self) {
        bump(&self.0.memory_suspend);
    }

    fn resume(&self) {
        bump(&self.0.memory_resume);
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        self.0.order.lock().push("memory");
        Ok(())
    }
}

struct MockExtras(Arc<Mocks>);

#[async_trait]
impl SuiteExtras for MockExtras {
    fn start(&self) {
        bump(&self.0.extras_start);
    }

    async fn display_changed(&self) -> anyhow::Result<()> {
        bump(&self.0.extras_display_changed);
        Ok(())
    }

    async fn before_helper_removed(&self) {}

    async fn dispose(&self) -> anyhow::Result<()> {
        self.0.order.lock().push("extras");
        Ok(())
    }
}

struct FakeRtss;

#[async_trait]
impl OverlayExtrasRtss for FakeRtss {
    async fn status(&self, _fresh: bool) -> anyhow::Result<RtssStatus> {
        unused()
    }

    async fn game_fps(&self, _pids: &[u32]) -> anyhow::Result<Option<GameFps>> {
        unused()
    }

    async fn hooked_exe(&self, _pids: &[u32]) -> anyhow::Result<Option<String>> {
        unused()
    }

    async fn set_frame_limit(&self, _exe: &str, _fps: i64) -> anyhow::Result<()> {
        unused()
    }

    async fn exclude_self(&self, _exe: &str) -> anyhow::Result<()> {
        unused()
    }

    async fn restore_all(&self) -> anyhow::Result<i64> {
        unused()
    }

    async fn osd_write(&self, _text: &str) -> anyhow::Result<bool> {
        unused()
    }

    async fn osd_release(&self) -> anyhow::Result<bool> {
        unused()
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct FakeExtrasPerformance;

#[async_trait]
impl OverlayExtrasPerformance for FakeExtrasPerformance {
    fn status(&self) -> PerformanceStatus {
        unreachable!("the extras are a fake in these tests")
    }

    async fn rtss_helper(&self) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn refresh(&self) -> anyhow::Result<PerformanceStatus> {
        unused()
    }
}

struct MockParts(Arc<Mocks>);

impl OverlaySuiteParts for MockParts {
    type Performance = MockPerformance;
    type Memory = MockMemory;
    type Extras = MockExtras;

    fn native(&self, _deps: NativeOpsDeps) -> Arc<dyn NativeOps> {
        Arc::new(FakeNative(self.0.clone()))
    }

    fn pads(&self, deps: PadReaderDeps) -> Arc<dyn SuitePads> {
        *self.0.pad_deps.lock() = Some(deps);
        Arc::new(FakePads(self.0.clone()))
    }

    fn ingame(&self, wiring: IngameWiring) -> Arc<dyn SuiteIngame> {
        *self.0.ingame_wiring.lock() = Some(wiring);
        Arc::new(FakeIngame(self.0.clone()))
    }

    fn overlay_window(&self, deps: OverlayWindowDeps) -> Arc<dyn SuiteOverlayWindow> {
        *self.0.overlay_deps.lock() = Some(deps);
        Arc::new(FakeOverlay(self.0.clone()))
    }

    fn home(&self, deps: HomeButtonServiceDeps) -> Arc<dyn SuiteHome> {
        *self.0.home_deps.lock() = Some(deps);
        Arc::new(FakeHome(self.0.clone()))
    }

    fn touch_swipe(&self, wiring: TouchSwipeWiring) -> Arc<dyn SuiteTouchSwipe> {
        *self.0.touch_wiring.lock() = Some(wiring);
        Arc::new(FakeTouch(self.0.clone()))
    }

    fn performance(&self, _wiring: PerformanceWiring) -> Arc<MockPerformance> {
        Arc::new(MockPerformance)
    }

    fn memory(&self, wiring: MemoryWiring<Self>) -> Arc<MockMemory> {
        *self.0.memory_in_session.lock() = Some(wiring.in_session);
        *self.0.memory_own_names.lock() = wiring.own_names;
        *self.0.memory_native.lock() = Some(wiring.native);
        let memory = Arc::new(MockMemory(self.0.clone()));
        *self.0.memory.lock() = Some(memory.clone());
        memory
    }

    fn rtss(&self, wiring: RtssWiring<Self>) -> Arc<dyn OverlayExtrasRtss> {
        *self.0.rtss_native.lock() = Some(wiring.native);
        Arc::new(FakeRtss)
    }

    fn extras_performance(
        &self,
        _performance: &Arc<MockPerformance>,
    ) -> Arc<dyn OverlayExtrasPerformance> {
        Arc::new(FakeExtrasPerformance)
    }

    fn extras(&self, deps: OverlayExtrasDeps) -> Arc<MockExtras> {
        *self.0.extras_deps.lock() = Some(deps);
        let extras = Arc::new(MockExtras(self.0.clone()));
        *self.0.extras.lock() = Some(extras.clone());
        extras
    }
}

struct FakeLauncher {
    running: bool,
}

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, _game: &Game, _options: Option<LaunchOptions>) -> LaunchResult {
        unreachable!("nothing is launched in these tests")
    }

    fn running(&self) -> Option<RunningGame> {
        self.running.then(|| RunningGame {
            game_id: "steam:1".to_string(),
            ..Default::default()
        })
    }

    fn track(&self, _game: &Game, _child: ChildProcess, _options: Option<TrackOptions>) {}

    async fn stop(&self, _game_id: &str) -> bool {
        true
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(Vec::new())
    }

    async fn processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        unused()
    }

    fn dispose(&self) {}
}

struct FakeLibrary;

impl OverlaySuiteLibrary for FakeLibrary {
    fn get_game(&self, _id: &str) -> Option<Game> {
        None
    }

    fn update_game(&self, _id: &str, _patch: GameUserPatch) -> anyhow::Result<()> {
        Ok(())
    }
}

struct FakeSystem;

#[async_trait]
impl OverlayExtrasSystem for FakeSystem {
    async fn perf(&self) -> anyhow::Result<PerfSample> {
        unused()
    }

    async fn status(&self) -> anyhow::Result<SystemStatus> {
        unused()
    }
}

struct FakeIntel(Arc<Mocks>);

#[async_trait]
impl IntelGraphics for FakeIntel {
    async fn status(&self) -> anyhow::Result<IntelGraphicsStatus> {
        unused()
    }

    async fn set(
        &self,
        _feature: IntelFeature,
        _value: &str,
    ) -> anyhow::Result<IntelGraphicsStatus> {
        unused()
    }

    fn dispose(&self) {
        bump(&self.0.intel_dispose);
    }
}

// --- setup -----------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct Initial {
    /// Default true.
    home: Option<bool>,
    folder: Option<String>,
    user_data: Option<PathBuf>,
    running: bool,
    out_of_sight: bool,
    ingame: bool,
    /// Default false.
    touch: bool,
}

#[derive(Default)]
struct Change {
    home: Option<bool>,
    game_bar: Option<bool>,
    /// `Some(None)`: no folder.
    folder: Option<Option<String>>,
    volume: Option<f64>,
    keyboard: Option<Vec<&'static str>>,
}

type LoadCall = (WindowId, Option<IndexMap<String, String>>);

struct Setup {
    suite: OverlaySuite<MockParts>,
    mocks: Arc<Mocks>,
    settings: Arc<SettingsStore>,
    events: Arc<EventBus>,
    /// Every event emitted on the bus (`deps.events.emit` of the original).
    emitted: Arc<Mutex<Vec<PlayOutEvent>>>,
    /// `deps.mainWindow.show` calls.
    shown: Arc<AtomicUsize>,
    /// `deps.loadOverlay` calls.
    loads: Arc<Mutex<Vec<LoadCall>>>,
    _dir: tempfile::TempDir,
}

fn setup(initial: Initial) -> Setup {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let settings = Arc::new(SettingsStore::new(dir.path().join("settings.json")));
    settings.mutate(|s| {
        s.input.home_button_enabled = initial.home.unwrap_or(true);
        s.input.home_override_game_bar = true;
        s.input.keyboard_combo = Vec::new();
        s.input.touch_swipe_overlay = initial.touch;
        s.music.folder = initial.folder.clone();
        s.music.volume = 1.0;
    });
    let emitted: Arc<Mutex<Vec<PlayOutEvent>>> = Arc::default();
    let events = Arc::new(EventBus::with_broadcast({
        let emitted = emitted.clone();
        move |_channel: &str, event: &PlayOutEvent| emitted.lock().push(event.clone())
    }));
    let mocks: Arc<Mocks> = Arc::default();
    let shown = Arc::new(AtomicUsize::new(0));
    let loads: Arc<Mutex<Vec<LoadCall>>> = Arc::default();
    let out_of_sight = initial.out_of_sight;
    let deps = OverlaySuiteDeps {
        settings: settings.clone(),
        library: Arc::new(FakeLibrary),
        launcher: Arc::new(FakeLauncher {
            running: initial.running,
        }),
        stop_game: None,
        events: events.clone(),
        log: Arc::new(|_name: &str| Logger::silent()),
        user_data: initial
            .user_data
            .clone()
            .unwrap_or_else(|| dir.path().join("data")),
        sdl_candidates: Arc::new(Vec::new),
        load_overlay: {
            let loads = loads.clone();
            Arc::new(
                move |win: &BrowserWindow, extra: Option<IndexMap<String, String>>| {
                    loads.lock().push((win.id(), extra));
                    async { Ok(()) }.boxed()
                },
            )
        },
        ingame_dir: initial.ingame.then(|| PathBuf::from("C:/res/ingame")),
        screen: crate::host::host(),
        show_keyboard: None,
        main_window: OverlaySuiteDepsMainWindow {
            hwnd: Arc::new(|| None),
            show: {
                let shown = shown.clone();
                Arc::new(move || bump(&shown))
            },
            out_of_sight: Some(Arc::new(move || out_of_sight)),
        },
        set_power_mode: Arc::new(|_mode| async { Ok(()) }.boxed()),
        system: Arc::new(FakeSystem),
        self_exe: Some("PlayOut.exe".to_string()),
        running_images: Arc::new(|| async { Some(HashSet::<String>::new()) }.boxed()),
        intel: Some(Arc::new(FakeIntel(mocks.clone()))),
    };
    let suite = create_overlay_suite_with(deps, MockParts(mocks.clone()));
    Setup {
        suite,
        mocks,
        settings,
        events,
        emitted,
        shown,
        loads,
        _dir: dir,
    }
}

impl Setup {
    fn change(&self, patch: Change) {
        self.settings.mutate(|s| {
            if let Some(home) = patch.home {
                s.input.home_button_enabled = home;
            }
            if let Some(game_bar) = patch.game_bar {
                s.input.home_override_game_bar = game_bar;
            }
            if let Some(keyboard) = &patch.keyboard {
                s.input.keyboard_combo = keyboard
                    .iter()
                    .map(|button| {
                        serde_json::from_value(json!(button)).expect("a controller button")
                    })
                    .collect();
            }
            if let Some(folder) = &patch.folder {
                s.music.folder = folder.clone();
            }
            if let Some(volume) = patch.volume {
                s.music.volume = volume;
            }
        });
    }

    /// `mocks.homeDeps.onHome()`.
    fn press_home(&self) {
        let on_home = self
            .mocks
            .home_deps
            .lock()
            .as_ref()
            .expect("the home button was created")
            .on_home
            .clone();
        on_home();
    }

    /// `mocks.homeDeps.inSession?.()`.
    fn home_in_session(&self) -> Option<bool> {
        let in_session = self
            .mocks
            .home_deps
            .lock()
            .as_ref()
            .expect("the home button was created")
            .in_session
            .clone();
        in_session.map(|in_session| in_session())
    }

    /// `mocks.padDeps?.closeGameBar?.() ?? false`.
    fn closes_game_bar(&self) -> bool {
        let close = self
            .mocks
            .pad_deps
            .lock()
            .as_ref()
            .and_then(|deps| deps.close_game_bar.clone());
        close.is_some_and(|close| close())
    }

    fn swipe(&self) {
        let on_swipe = self
            .mocks
            .touch_wiring
            .lock()
            .as_ref()
            .expect("the touch swipe watcher was created")
            .on_swipe
            .clone();
        on_swipe();
    }

    fn session_started(&self, game_id: &str) {
        self.events
            .emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: game_id.to_string(),
                started_at: String::new(),
            }));
    }

    fn session_ended(&self, game_id: &str) {
        self.events
            .emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
                game_id: game_id.to_string(),
                started_at: String::new(),
                ended_at: String::new(),
                minutes: 0,
            }));
    }

    fn stream(&self, state: StreamSessionState) {
        self.events
            .emit(PlayOutEvent::StreamingSession(StreamSession {
                game_id: "remote:h:1".to_string(),
                host_id: "h".to_string(),
                host_name: "PC".to_string(),
                state,
                message: None,
            }));
    }

    fn pad_events(&self) -> Vec<OverlayPadState> {
        self.emitted
            .lock()
            .iter()
            .filter_map(|event| match event {
                PlayOutEvent::OverlayPad(state) => Some(state.clone()),
                _ => None,
            })
            .collect()
    }

    fn send_pads(&self, pads: &[PadInfo]) {
        let listeners: Vec<PadListener> = self
            .mocks
            .pads_listeners
            .lock()
            .iter()
            .map(|(_, listener)| listener.clone())
            .collect();
        for listener in listeners {
            listener(pads);
        }
    }

    fn closes(&self) -> Vec<Option<CloseOptions>> {
        self.mocks.overlay_close.lock().clone()
    }
}

const NO_REFOCUS: Option<CloseOptions> = Some(CloseOptions {
    refocus: Some(false),
});

/// `for (let i = 0; i < 5; i++) await new Promise((r) => setImmediate(r))`.
async fn settle() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

/// `vi.waitFor(..)`.
async fn wait_for(what: &str, check: impl Fn() -> bool) {
    for _ in 0..400 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

fn window(exe: &str, fullscreen: bool) -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "99".to_string(),
        pid: 50,
        exe: exe.to_string(),
        title: String::new(),
        rect: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        monitor: None,
        fullscreen,
        exclusive: false,
    }
}

fn pad(buttons: u32) -> PadInfo {
    serde_json::from_value(json!({ "id": "p1", "name": "Pad", "buttons": buttons })).expect("a pad")
}

// --- createOverlaySuite: home button and overlay window ------------------------------------------------------------------

#[tokio::test]
async fn opens_the_overlay_on_home_only_during_a_playout_game_otherwise_it_brings_playout_forward()
{
    let away = setup(Initial {
        out_of_sight: true,
        ..Default::default()
    });
    away.press_home();
    settle().await;
    assert_eq!(count(&away.shown), 1);
    assert_eq!(count(&away.mocks.overlay_toggle), 0);

    // A game PlayOut launched runs: the overlay, never PlayOut's window.
    let in_game = setup(Initial {
        out_of_sight: true,
        running: true,
        ..Default::default()
    });
    in_game.press_home();
    settle().await;
    assert_eq!(count(&in_game.shown), 0);
    assert_eq!(count(&in_game.mocks.overlay_toggle), 1);

    // PlayOut on screen, no PlayOut game: never the overlay. PlayOut comes forward over the desktop or a window.
    let shown = setup(Initial::default());
    shown
        .mocks
        .foreground
        .lock()
        .push_back(window("C:/Windows/explorer.exe", true));
    shown.press_home();
    settle().await;
    assert_eq!(count(&shown.shown), 1);
    shown
        .mocks
        .foreground
        .lock()
        .push_back(window("C:/Apps/notes.exe", false));
    shown.press_home();
    settle().await;
    assert_eq!(count(&shown.shown), 2);
    // A game started elsewhere, full screen: PlayOut stays behind it (nothing is pulled over the game).
    shown
        .mocks
        .foreground
        .lock()
        .push_back(window("D:/Games/Other.exe", true));
    shown.press_home();
    settle().await;
    assert_eq!(count(&shown.shown), 2);
    assert_eq!(count(&shown.mocks.overlay_toggle), 0);
    // Nor through the IPC's open.
    shown.suite.open().await;
    assert_eq!(count(&shown.mocks.overlay_open), 0);
}

#[tokio::test]
async fn follows_the_sessions_the_overlay_opens_in_one_closes_at_its_end_and_not_after_it() {
    let t = setup(Initial::default());
    t.suite.start();
    t.session_started("g1");
    t.press_home();
    assert_eq!(count(&t.mocks.overlay_toggle), 1);
    t.suite.open().await;
    assert_eq!(count(&t.mocks.overlay_open), 1);
    // The game ends (the overlay open, or an open still under way that state() does not show yet): close is asked
    // every time, and runs after the open.
    t.mocks.overlay_close.lock().clear();
    t.session_ended("g1");
    assert!(t.closes().contains(&NO_REFOCUS));
    t.mocks.foreground.lock().push_back(ForegroundWindow {
        hwnd: "1".to_string(),
        pid: 1,
        ..window("explorer.exe", false)
    });
    t.press_home();
    settle().await;
    assert_eq!(count(&t.mocks.overlay_toggle), 1);
    assert_eq!(count(&t.shown), 1);
    // The power helper's memory cleanup is not asked for outside games.
    let in_session = t
        .mocks
        .memory_in_session
        .lock()
        .clone()
        .expect("the memory service was created");
    assert!(!in_session());
}

#[tokio::test]
async fn counts_a_stream_playout_started_as_a_session_home_opens_the_overlay_and_its_end_closes_it()
{
    let t = setup(Initial::default());
    t.suite.start();
    let session_changes = count(&t.mocks.home_session_changed);
    t.stream(StreamSessionState::Preparing);
    assert_eq!(t.home_in_session(), Some(false));
    t.stream(StreamSessionState::Connecting);
    assert_eq!(t.home_in_session(), Some(true));
    assert_eq!(count(&t.mocks.home_session_changed), session_changes + 1);
    t.stream(StreamSessionState::Streaming);
    assert_eq!(count(&t.mocks.home_session_changed), session_changes + 1);
    t.press_home();
    assert_eq!(count(&t.mocks.overlay_toggle), 1);
    t.suite.open().await;
    assert_eq!(count(&t.mocks.overlay_open), 1);
    t.mocks.overlay_close.lock().clear();
    t.stream(StreamSessionState::Ended);
    assert_eq!(t.home_in_session(), Some(false));
    assert_eq!(count(&t.mocks.home_session_changed), session_changes + 2);
    assert!(t.closes().contains(&NO_REFOCUS));
}

#[tokio::test]
async fn keeps_game_bar_closed_only_during_a_session_the_reader_restarts_with_it_and_the_home_service_follows(
) {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(t.home_in_session(), Some(false));
    assert!(!t.closes_game_bar());
    assert_eq!(count(&t.mocks.pads_start), 1);
    t.session_started("g1");
    assert_eq!(t.home_in_session(), Some(true));
    assert_eq!(count(&t.mocks.home_session_changed), 1);
    assert!(t.closes_game_bar());
    // Restarted to start closing Game Bar.
    assert_eq!(count(&t.mocks.pads_stop), 1);
    assert_eq!(count(&t.mocks.pads_start), 2);
    t.session_ended("g1");
    assert_eq!(count(&t.mocks.home_session_changed), 2);
    assert!(!t.closes_game_bar());
    assert_eq!(count(&t.mocks.pads_stop), 2);
    assert_eq!(count(&t.mocks.pads_start), 3);
}

#[tokio::test]
async fn runs_the_reader_for_the_on_screen_keyboards_buttons_with_the_home_button_off() {
    let t = setup(Initial {
        home: Some(false),
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(count(&t.mocks.pads_start), 0);
    t.change(Change {
        keyboard: Some(vec!["ls", "rs"]),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_start), 1);
}

#[tokio::test]
async fn starts_the_reader_and_creates_the_window_when_the_home_button_is_on() {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(count(&t.mocks.pads_start), 1);
    assert_eq!(count(&t.mocks.overlay_create), 1);
}

#[tokio::test]
async fn does_not_restart_a_reader_that_gave_up_on_unrelated_settings_changes() {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    t.change(Change {
        volume: Some(0.5),
        ..Default::default()
    });
    t.change(Change {
        volume: Some(0.4),
        ..Default::default()
    });
    t.change(Change {
        folder: Some(Some("D:\\Music".to_string())),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_start), 1);
    assert_eq!(count(&t.mocks.pads_stop), 0);
}

#[tokio::test]
async fn starts_and_stops_the_reader_only_when_the_home_button_setting_changes() {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    t.change(Change {
        home: Some(false),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_stop), 1);
    t.change(Change {
        volume: Some(0.2),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_stop), 1);
    t.change(Change {
        home: Some(true),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_start), 2);
}

#[tokio::test]
async fn creates_the_overlay_window_for_the_music_player_while_the_home_button_is_off() {
    let t = setup(Initial {
        home: Some(false),
        folder: None,
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(count(&t.mocks.overlay_create), 0);
    assert_eq!(count(&t.mocks.pads_start), 0);
    t.change(Change {
        folder: Some(Some("D:\\Music".to_string())),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.overlay_create), 1);
    assert_eq!(count(&t.mocks.pads_start), 0);
}

#[tokio::test]
async fn creates_the_window_at_start_when_only_a_music_folder_is_set() {
    let t = setup(Initial {
        home: Some(false),
        folder: Some("D:\\Music".to_string()),
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(count(&t.mocks.overlay_create), 1);
    assert_eq!(count(&t.mocks.pads_start), 0);
    assert_eq!(count(&t.mocks.pads_stop), 1);
}

#[tokio::test]
async fn restarts_the_reader_on_resume_after_sleep_even_with_unchanged_settings() {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    t.suite.suspend();
    assert_eq!(count(&t.mocks.pads_stop), 1);
    t.suite.resume();
    assert_eq!(count(&t.mocks.pads_start), 2);
}

#[tokio::test]
async fn stops_following_settings_after_dispose() {
    let t = setup(Initial {
        home: Some(true),
        ..Default::default()
    });
    t.suite.start();
    t.suite.dispose().await;
    t.change(Change {
        home: Some(false),
        ..Default::default()
    });
    t.change(Change {
        home: Some(true),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_start), 1);
}

#[tokio::test]
async fn starts_the_reader_again_when_turn_off_xbox_game_bar_changes_in_a_game_so_it_knows_whether_to_close_game_bar(
) {
    let t = setup(Initial {
        home: Some(true),
        running: true,
        ..Default::default()
    });
    t.suite.start();
    t.change(Change {
        game_bar: Some(false),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_stop), 1);
    assert_eq!(count(&t.mocks.pads_start), 2);
    t.change(Change {
        volume: Some(0.3),
        ..Default::default()
    });
    assert_eq!(count(&t.mocks.pads_start), 2);
}

#[tokio::test]
async fn hands_a_program_the_last_run_left_paused_to_the_overlay_to_resume() {
    let dir = tempfile::Builder::new()
        .prefix("playout-suite-")
        .tempdir()
        .expect("a temporary folder");
    std::fs::create_dir_all(dir.path().join("overlay")).expect("the overlay folder");
    let file = dir.path().join("overlay").join("paused.json");
    std::fs::write(
        &file,
        json!({ "pid": 4242, "created": 99, "program": "Game.exe" }).to_string(),
    )
    .expect("the pause record");
    let t = setup(Initial {
        user_data: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    t.suite.start();
    let expected = PausedRecord {
        pid: 4242,
        created: 99,
        program: "Game.exe".to_string(),
    };
    wait_for("the pause record to be adopted", || {
        t.mocks.overlay_adopted.lock().contains(&expected)
    })
    .await;
}

#[tokio::test]
async fn forgets_a_pause_record_it_cannot_read() {
    let dir = tempfile::Builder::new()
        .prefix("playout-suite-")
        .tempdir()
        .expect("a temporary folder");
    std::fs::create_dir_all(dir.path().join("overlay")).expect("the overlay folder");
    let file = dir.path().join("overlay").join("paused.json");
    std::fs::write(
        &file,
        json!({ "pid": "x", "program": "Game.exe" }).to_string(),
    )
    .expect("the pause record");
    let t = setup(Initial {
        user_data: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    t.suite.start();
    wait_for("the pause record to be removed", || !file.exists()).await;
    assert!(t.mocks.overlay_adopted.lock().is_empty());
}

// --- createOverlaySuite: overlay extras ------------------------------------------------------------------------------------

#[tokio::test]
async fn wires_the_extras_to_the_native_host_the_power_helper_and_the_settings() {
    let t = setup(Initial::default());
    let extras = t
        .mocks
        .extras
        .lock()
        .clone()
        .expect("the extras were created");
    assert!(Arc::ptr_eq(&t.suite.extras, &extras));
    let (self_exe, rtss) = {
        let deps = t.mocks.extras_deps.lock();
        let deps = deps.as_ref().expect("the extras' dependencies");
        (deps.self_exe.clone(), deps.rtss.clone())
    };
    assert_eq!(self_exe.as_deref(), Some("PlayOut.exe"));
    // `store` and `autoHdr` are there by their types; the RTSS service is the one made for the suite.
    assert!(rtss.dispose().await.is_ok());
    // The RTSS service got the native host (and the power helper, through the performance service it is given).
    assert!(t.mocks.rtss_native.lock().is_some());
    t.suite.start();
    assert_eq!(count(&t.mocks.extras_start), 1);
}

#[tokio::test]
async fn tells_the_extras_about_a_display_change_sync_re_applies() {
    let t = setup(Initial::default());
    {
        let mut monitor = t.mocks.overlay_monitor.lock();
        monitor.push_back("DISPLAY1".to_string());
        monitor.push_back("DISPLAY1".to_string());
    }
    t.suite
        .set_display_mode(DisplayMode {
            width: 1920,
            height: 1200,
            hz: 120.0,
        })
        .await
        .expect("the display mode is set");
    assert!(count(&t.mocks.set_display_mode) > 0);
    assert_eq!(count(&t.mocks.extras_display_changed), 1);
}

#[tokio::test]
async fn releases_the_performance_overlay_before_the_native_host_stops() {
    let t = setup(Initial::default());
    t.suite.start();
    t.suite.dispose().await;
    let order: Vec<&str> = t
        .mocks
        .order
        .lock()
        .iter()
        .copied()
        .filter(|part| *part != "memory")
        .collect();
    assert_eq!(order, ["extras", "native"]);
    assert_eq!(count(&t.mocks.intel_dispose), 1);
}

#[tokio::test]
async fn runs_the_memory_cleanup_only_once_started_pauses_it_for_sleep_and_stops_it_before_the_native_host(
) {
    let t = setup(Initial::default());
    let memory = t
        .mocks
        .memory
        .lock()
        .clone()
        .expect("the memory service was created");
    assert!(Arc::ptr_eq(&t.suite.memory, &memory));
    // The native host, the helper (through the session check) and the system tier (through the performance
    // service) are handed over.
    assert!(t.mocks.memory_native.lock().is_some());
    assert!(t.mocks.memory_in_session.lock().is_some());
    // PlayOut's own exe is never trimmed, whatever it is called.
    assert_eq!(*t.mocks.memory_own_names.lock(), ["PlayOut.exe"]);
    // A --mock run never calls start(): nothing is sampled or trimmed.
    assert_eq!(count(&t.mocks.memory_start), 0);
    t.suite.start();
    assert_eq!(count(&t.mocks.memory_start), 1);
    t.suite.suspend();
    assert_eq!(count(&t.mocks.memory_suspend), 1);
    t.suite.resume();
    assert_eq!(count(&t.mocks.memory_resume), 1);
    t.suite.dispose().await;
    let order: Vec<&str> = t
        .mocks
        .order
        .lock()
        .iter()
        .copied()
        .filter(|part| *part != "extras")
        .collect();
    assert_eq!(order, ["memory", "native"]);
}

#[tokio::test]
async fn exposes_the_intel_graphics_settings_it_was_given() {
    let t = setup(Initial::default());
    t.suite.intel.dispose();
    assert_eq!(count(&t.mocks.intel_dispose), 1);
}

// --- createOverlaySuite: in-game overlay -----------------------------------------------------------------------------------

fn game_window() -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "500".to_string(),
        pid: 7,
        exe: "D:/Games/Game.exe".to_string(),
        title: "Game".to_string(),
        rect: Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        monitor: None,
        fullscreen: true,
        exclusive: true,
    }
}

fn game_target() -> OverlayTarget {
    OverlayTarget {
        hwnd: "500".to_string(),
        pid: 7,
        exclusive: true,
        program: "Game.exe".to_string(),
    }
}

#[tokio::test]
async fn is_left_out_without_its_folder() {
    let t = setup(Initial::default());
    assert!(t.mocks.ingame_wiring.lock().is_none());
    assert!(t
        .mocks
        .overlay_deps
        .lock()
        .as_ref()
        .expect("the overlay window was created")
        .ingame
        .is_none());
}

#[tokio::test]
async fn loads_the_offscreen_page_with_ingame_1_and_toasts_through_overlay_ingame_notice() {
    let t = setup(Initial {
        ingame: true,
        ..Default::default()
    });
    assert!(t
        .mocks
        .overlay_deps
        .lock()
        .as_ref()
        .expect("the overlay window was created")
        .ingame
        .is_some());
    let wiring = t
        .mocks
        .ingame_wiring
        .lock()
        .clone()
        .expect("the in-game overlay was created");
    let win = BrowserWindow::from_id(&crate::host::host(), WindowId::next());
    (wiring.load)(&win).await.expect("the page loads");
    let mut query = IndexMap::new();
    query.insert("ingame".to_string(), "1".to_string());
    assert_eq!(*t.loads.lock(), [(win.id(), Some(query))]);
    (wiring.notify)("steam:1", "Spelunky 2", "crashed");
    assert!(t
        .emitted
        .lock()
        .contains(&PlayOutEvent::OverlayIngameNotice(
            OverlayIngameNoticePayload {
                game_id: "steam:1".to_string(),
                title: "Spelunky 2".to_string(),
                message: "crashed".to_string(),
            }
        )));
}

#[tokio::test]
async fn sends_the_pads_while_the_in_game_overlay_is_shown_and_only_then() {
    let t = setup(Initial {
        ingame: true,
        ..Default::default()
    });
    t.suite.start();
    t.send_pads(&[pad(1)]);
    assert!(t.pad_events().is_empty());

    *t.mocks.pads_list.lock() = vec![pad(1)];
    t.mocks.ingame_show_on_open.store(true, Ordering::SeqCst);
    let ingame = t
        .mocks
        .overlay_deps
        .lock()
        .as_ref()
        .expect("the overlay window was created")
        .ingame
        .clone()
        .expect("the in-game overlay is handed to the overlay window");
    let opened = ingame
        .try_open(
            &game_target(),
            &game_window(),
            TryOpenOptions { hold: false },
        )
        .await
        .expect("the in-game overlay answers");
    assert!(opened);
    // The first snapshot follows the open's 'overlay:state' (sent once tryOpen has returned).
    assert!(t.pad_events().is_empty());
    settle().await;
    assert_eq!(t.pad_events(), [OverlayPadState { pads: vec![pad(1)] }]);
    t.send_pads(&[pad(0)]);
    assert_eq!(
        t.pad_events().last(),
        Some(&OverlayPadState { pads: vec![pad(0)] })
    );

    ingame.close().await.expect("the in-game overlay closes");
    assert!(count(&t.mocks.ingame_close) > 0);
    t.suite.dispose().await;
    assert!(count(&t.mocks.ingame_dispose) > 0);
    assert!(t.mocks.pads_listeners.lock().is_empty());
}

/// Not in the original: on a runtime with several threads (the app's) the first snapshot could overtake the open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sends_the_first_pads_after_the_opens_state_on_several_threads_too() {
    let t = setup(Initial {
        ingame: true,
        ..Default::default()
    });
    t.suite.start();
    *t.mocks.pads_list.lock() = vec![pad(1)];
    t.mocks.ingame_show_on_open.store(true, Ordering::SeqCst);
    let ingame = t
        .mocks
        .overlay_deps
        .lock()
        .as_ref()
        .expect("the overlay window was created")
        .ingame
        .clone()
        .expect("the in-game overlay is handed to the overlay window");
    assert!(ingame
        .try_open(
            &game_target(),
            &game_window(),
            TryOpenOptions { hold: false },
        )
        .await
        .expect("the in-game overlay answers"));
    // The open is slow to go on: no pads before its state.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(t.pad_events().is_empty());
    t.events.emit(PlayOutEvent::OverlayState(OverlayState {
        open: true,
        ..CLOSED_STATE
    }));
    wait_for("the first pads", || !t.pad_events().is_empty()).await;
    assert_eq!(t.pad_events(), [OverlayPadState { pads: vec![pad(1)] }]);
    t.suite.dispose().await;
}

#[tokio::test]
async fn closes_the_overlay_when_the_in_game_overlay_ends_by_itself() {
    let t = setup(Initial {
        ingame: true,
        ..Default::default()
    });
    let ended = t
        .mocks
        .ingame_ended
        .lock()
        .clone()
        .expect("the suite listens for the in-game overlay's end");
    ended("the game exited");
    assert!(t.closes().contains(&NO_REFOCUS));
}

#[tokio::test]
async fn scans_a_game_for_anti_cheat_when_its_session_starts() {
    let t = setup(Initial {
        ingame: true,
        ..Default::default()
    });
    t.suite.start();
    t.session_started("steam:1");
    assert_eq!(*t.mocks.ingame_prewarm.lock(), ["steam:1"]);
}

// --- createOverlaySuite: touch swipe -----------------------------------------------------------------------------------------

#[tokio::test]
async fn watches_touches_only_while_a_game_runs_and_the_setting_is_on() {
    let t = setup(Initial {
        touch: true,
        ..Default::default()
    });
    t.suite.start();
    assert_eq!(t.mocks.touch_set.lock().last(), Some(&false));
    t.session_started("steam:1");
    assert_eq!(t.mocks.touch_set.lock().last(), Some(&true));
    t.session_ended("steam:1");
    assert_eq!(t.mocks.touch_set.lock().last(), Some(&false));
    t.suite.dispose().await;
    assert!(count(&t.mocks.touch_dispose) > 0);
}

#[tokio::test]
async fn stays_off_when_the_setting_is_off_and_a_swipe_opens_the_overlay_in_a_game_only() {
    let t = setup(Initial {
        touch: false,
        running: true,
        ..Default::default()
    });
    t.suite.start();
    t.session_started("steam:1");
    assert!(!t.mocks.touch_set.lock().contains(&true));
    t.swipe();
    assert_eq!(count(&t.mocks.overlay_open), 1);
    t.mocks.overlay_state.lock().push_back(OverlayState {
        open: true,
        ..CLOSED_STATE
    });
    t.swipe();
    assert_eq!(count(&t.mocks.overlay_open), 1);
    t.session_ended("steam:1");
    t.swipe();
    assert_eq!(count(&t.mocks.overlay_open), 1);
}
