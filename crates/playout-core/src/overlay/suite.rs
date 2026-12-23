//! The home button and everything the overlay controls, put together (docs/home-overlay.md): the controller reader
//! and the native helpers, the home button (with its Steam and Game Bar overrides), the overlay window, power
//! profiles, the display controls and media. main_process.rs creates it once; the IPC handlers call it.
//!
//! The overlay (window and in-game), its touch swipe, power profiles, the power helper and the per-game extras work
//! only while a game PlayOut launched runs (a session). Outside one the Home button only brings PlayOut forward.
//!
//! PORT-NOTE: how the parts are put together.
//!
//! * The TypeScript tests replaced the modules this file imports (`vi.mock`). The seam for that here is
//!   [`OverlaySuiteParts`]: one method for each `createFoo(deps)` the original called, given the same dependencies.
//!   [`RealOverlaySuiteParts`] calls the real modules ([`create_overlay_suite`]); a test passes its own
//!   ([`create_overlay_suite_with`]). Everything the original decided itself (what a session is, when the reader
//!   runs, what the Home button does, the order of the shutdown) is in this file's own code and runs against either.
//! * The services the IPC handlers reach through the suite (`performance`, `memory`, `extras`) keep their real types:
//!   they are associated types of the parts, so `suite.extras` is an `Arc<OverlayExtras>` in the app.
//! * `void promise` calls (the Home button, a session's end) run on the tokio runtime the suite was created on. The
//!   overlay window queues an operation when it is called, as the original did, so the order of two such calls is the
//!   order they were made in.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::{ApplyPowerProfileChoice, ApplyPowerProfileOptions, Unsubscribe};
use playout_shared::overlay::{
    DisplayMode, DisplayStatus, HomeButtonStatus, HomeButtonStatusReader,
    HomeButtonStatusReaderState, MediaAction, MediaSession, MusicLibrary, OverlayPadState,
    OverlayState, PadInfo, PerformanceStatus,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, GameUserPatch, OverlayIngameNoticePayload, PerfSample, PlayOutEvent, PlayOutEventName,
    PowerMode, Settings, StreamSessionState, SystemStatus,
};
use serde_json::Value;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::JoinHandle;

use super::auto_hdr::{create_auto_hdr, reg_command, AutoHdrDeps};
use super::competitive::{competitive_under, CompetitiveTarget};
use super::extras::{
    create_overlay_extras, DisplayFn, HdrStateFn, OverlayExtras, OverlayExtrasDeps,
    OverlayExtrasLauncher, OverlayExtrasPerformance, OverlayExtrasRtss, OverlayExtrasSystem,
};
use super::game_extras_store::create_game_extras_store;
use super::ingame::session::TryOpenOptions;
use super::overlay_logic::{is_shell_program, ForegroundWindow, OverlayTarget, CLOSED_STATE};
use super::overlay_window::{
    create_overlay_window, CloseOptions, HostScreen, OverlayIngame, OverlayNative, OverlayWin,
    OverlayWindow, OverlayWindowDeps, PauseBlockedTarget, PausedRecord, PausedStore,
    RunningImagesFn,
};
use super::pause_owners::{create_pause_owners, pause_process_of, PauseProcess};
use crate::events::EventBus;
use crate::home_button::service::{
    create_home_button_service, HomeButtonPadReader, HomeButtonService, HomeButtonServiceDeps,
};
use crate::host::{BrowserWindow, Host};
use crate::i18n::t_main;
use crate::intel::intel_graphics::{
    create_intel_graphics, CreateIntelGraphicsOptions, IntelGraphics,
};
use crate::launcher::types::{LauncherService, RunningGame};
use crate::logger::Logger;
use crate::media::media_service::{
    create_media_service, MediaNative, MediaService, MediaServiceDeps,
};
use crate::native_host::native_ops::{create_native_ops, NativeOps, NativeOpsDeps, PauseResult};
use crate::native_host::pad_reader::{
    create_pad_reader, PadReader, PadReaderDeps, ReaderState, ReaderStatus,
};
use crate::native_host::sdl::sdl_dir_for;
use crate::store::settings_store::SettingsStore;

/// How often the foreground is checked while the in-game overlay is shown.
pub const INGAME_FOREGROUND_POLL_MS: u64 = 1000;

/// The native helpers' PowerShell host closes after this long unused, outside a session only.
const NATIVE_IDLE_MS: u64 = 10 * 60_000;

/// The longest the in-game overlay's first pad snapshot waits for the 'overlay:state' of its open.
const OPEN_STATE_WAIT_MS: u64 = 1000;

/// How long the shutdown waits for the services that put Windows back as it was.
const DISPOSE_WAIT_MS: u64 = 5000;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

// ---------------------------------------------------------------------------------------------------------------
// The dependencies
// ---------------------------------------------------------------------------------------------------------------

/// `(name) => Logger`.
pub type LogFactory = Arc<dyn Fn(&str) -> Logger + Send + Sync>;
/// `() => boolean`.
pub type BoolFn = Arc<dyn Fn() -> bool + Send + Sync>;
/// `(win, extraQuery?) => Promise<void>`.
pub type LoadOverlayFn = Arc<
    dyn Fn(
            &BrowserWindow,
            Option<IndexMap<String, String>>,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;
/// `(win) => Promise<void>`.
pub type LoadWindowFn =
    Arc<dyn Fn(&BrowserWindow) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `(gameId) => Promise<boolean> | null`.
pub type StopGameFn = Arc<dyn Fn(&str) -> Option<BoxFuture<'static, bool>> + Send + Sync>;
/// `(mode) => Promise<void>`.
pub type SetPowerModeFn =
    Arc<dyn Fn(PowerMode) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// The library as the suite and its services use it (TS: the inline `library: { getGame, getGameView?, viewGames?,
/// games?, updateGame }`). The library service is one.
pub trait OverlaySuiteLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
    /// A game as shown (tag edits applied): the overlay finds a competitive game under it. A library without it
    /// (TS: `getGameView?`) answers with the game as stored.
    fn get_game_view(&self, id: &str) -> Option<Game> {
        self.get_game(id)
    }
    /// Every game as shown; `None`: this library has no such list (TS: `viewGames?`).
    fn view_games(&self) -> Option<Vec<Game>> {
        None
    }
    /// Every game as stored; `None`: this library has no such list (TS: `games?`).
    fn games(&self) -> Option<Vec<Game>> {
        None
    }
    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<()>;
}

/// PlayOut's main window: its native handle, bringing it forward, and whether it is out of sight (minimized, or
/// hidden to the tray by Minimize to tray).
#[derive(Clone)]
pub struct OverlaySuiteDepsMainWindow {
    pub hwnd: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub show: Arc<dyn Fn() + Send + Sync>,
    pub out_of_sight: Option<BoolFn>,
}

impl OverlaySuiteDepsMainWindow {
    fn is_out_of_sight(&self) -> bool {
        self.out_of_sight
            .as_ref()
            .is_some_and(|out_of_sight| out_of_sight())
    }
}

pub struct OverlaySuiteDeps {
    /// The settings store: read, deep-merged (the overlay's extra tiles: sync, performance overlay, CPU boost),
    /// mutated (replace semantics: removing a preset's CPU boost override) and followed.
    // PORT-NOTE: the store itself rather than an inline `{ get, update, mutate?, onChange }`: every service the suite
    // creates declares its own view of the settings and implements it for the store.
    pub settings: Arc<SettingsStore>,
    pub library: Arc<dyn OverlaySuiteLibrary>,
    /// running(), stop(), the running game's live processes (Dynamic TDP measures their frame rate) and every
    /// running process (the memory cleanup decides from it what it may trim).
    pub launcher: Arc<dyn LauncherService>,
    /// Close the running game for the overlay's Close game, when something other than the launcher started it and
    /// closes it more gently (a PeerParty split-screen session: its copies get time to save). Absent or answering
    /// `None`: the launcher's stop.
    pub stop_game: Option<StopGameFn>,
    pub events: Arc<EventBus>,
    pub log: LogFactory,
    pub user_data: PathBuf,
    /// Folders that may hold an x64 SDL2.dll (PlayOut's Ryujinx), for PlayStation and Switch controllers.
    pub sdl_candidates: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    // NOT-PORTED: `preload` (the path of Electron's preload script). There is no preload bridge: the overlay's page
    // is PlayOut's own UI and reaches the API directly.
    /// Load the app page with ?overlay=1 into the overlay window; `extraQuery` adds to the query (the in-game
    /// overlay's offscreen window: ingame=1).
    pub load_overlay: LoadOverlayFn,
    /// resources\ingame (unpacked), holding PlayOutIngame64.exe and PlayOutOverlay64.dll: the in-game overlay over
    /// games in true exclusive full screen. Absent: the window overlay only.
    pub ingame_dir: Option<PathBuf>,
    /// The host's screen (Electron's `screen`).
    pub screen: Arc<dyn Host>,
    /// Open the on-screen keyboard (Settings › Controls › On-screen keyboard's buttons).
    pub show_keyboard: Option<Arc<dyn Fn() + Send + Sync>>,
    pub main_window: OverlaySuiteDepsMainWindow,
    pub set_power_mode: SetPowerModeFn,
    /// CPU, GPU and memory use and the battery, for the performance overlay drawn by RivaTuner.
    pub system: Arc<dyn OverlayExtrasSystem>,
    /// PlayOut's own exe name (RivaTuner is told not to hook it); `None` in development.
    pub self_exe: Option<String>,
    /// Lower-case image names of the running processes, or `None` when unknown: the overlay never pauses a game
    /// while an anti-cheat service runs (the same check as Enhanced Sleep/Wake).
    pub running_images: RunningImagesFn,
    /// Tests: the Intel graphics driver settings (default: main/intel, a lazily started PowerShell worker).
    pub intel: Option<Arc<dyn IntelGraphics>>,
}

// ---------------------------------------------------------------------------------------------------------------
// The parts
// ---------------------------------------------------------------------------------------------------------------

/// The controller reader as the suite uses it (`PadReader`).
pub trait SuitePads: Send + Sync {
    /// Start reading (no-op while running).
    fn start(&self);
    fn stop(&self);
    fn pads(&self) -> Vec<PadInfo>;
    /// Called with every change of the pads (connection or buttons).
    fn on_pads(&self, listener: Arc<dyn Fn(&[PadInfo]) + Send + Sync>) -> Unsubscribe;
    fn status(&self) -> HomeButtonStatusReader;
    fn on_status(
        &self,
        listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe;
}

fn reader_status(status: &ReaderStatus) -> HomeButtonStatusReader {
    HomeButtonStatusReader {
        state: match status.state {
            ReaderState::Starting => HomeButtonStatusReaderState::Starting,
            ReaderState::Running => HomeButtonStatusReaderState::Running,
            ReaderState::Unavailable => HomeButtonStatusReaderState::Unavailable,
        },
        message: status.message.clone(),
    }
}

impl SuitePads for PadReader {
    fn start(&self) {
        PadReader::start(self);
    }

    fn stop(&self) {
        PadReader::stop(self);
    }

    fn pads(&self) -> Vec<PadInfo> {
        PadReader::pads(self)
    }

    fn on_pads(&self, listener: Arc<dyn Fn(&[PadInfo]) + Send + Sync>) -> Unsubscribe {
        PadReader::on_pads(self, move |pads| listener(pads))
    }

    fn status(&self) -> HomeButtonStatusReader {
        reader_status(&PadReader::status(self))
    }

    fn on_status(
        &self,
        listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe {
        PadReader::on_status(self, move |status| listener(&reader_status(status)))
    }
}

/// The reader as the home button takes it.
struct PadsForHome(Arc<dyn SuitePads>);

impl HomeButtonPadReader for PadsForHome {
    fn pads(&self) -> Vec<PadInfo> {
        self.0.pads()
    }

    fn on_pads(&self, listener: Arc<dyn Fn(&[PadInfo]) + Send + Sync>) -> Unsubscribe {
        self.0.on_pads(listener)
    }

    fn status(&self) -> HomeButtonStatusReader {
        self.0.status()
    }

    fn on_status(
        &self,
        listener: Arc<dyn Fn(&HomeButtonStatusReader) + Send + Sync>,
    ) -> Unsubscribe {
        self.0.on_status(listener)
    }
}

/// The in-game overlay as the suite uses it (`IngameOverlay`, ingame/service).
#[async_trait]
pub trait SuiteIngame: Send + Sync {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> anyhow::Result<bool>;
    async fn close(&self) -> anyhow::Result<()>;
    fn active(&self) -> bool;
    fn active_pid(&self) -> Option<i64>;
    fn on_ended(&self, listener: Arc<dyn Fn(&str) + Send + Sync>) -> Unsubscribe;
    /// Scan a game's folder for anti-cheat ahead of the first press.
    fn prewarm(&self, game_id: &str);
    /// The offscreen window, for the event broadcast.
    fn window(&self) -> Option<BrowserWindow>;
    fn dispose(&self);
}

/// What `createIngameOverlay` is given.
#[derive(Clone)]
pub struct IngameWiring {
    pub log: LogFactory,
    pub settings: Arc<SettingsStore>,
    pub running: Arc<dyn Fn() -> Option<RunningGame> + Send + Sync>,
    pub game: Arc<dyn Fn(&str) -> Option<Game> + Send + Sync>,
    pub games: Arc<dyn Fn() -> Vec<Game> + Send + Sync>,
    pub running_images: RunningImagesFn,
    /// resources\ingame (unpacked): PlayOutIngame64.exe and PlayOutOverlay64.dll.
    pub helper_dir: PathBuf,
    /// Load the app page with ?overlay=1&ingame=1 into the offscreen window.
    pub load: LoadWindowFn,
    /// The display scale factor of the monitor a window is on.
    pub scale_factor: Arc<dyn Fn(&ForegroundWindow) -> f64 + Send + Sync>,
    pub pads: Arc<dyn Fn() -> Vec<PadInfo> + Send + Sync>,
    /// Tell the user (a toast in the main window): the game's id, its title, the message.
    pub notify: Arc<dyn Fn(&str, &str, &str) + Send + Sync>,
}

/// The overlay window as the suite uses it (`OverlayWindow`). An operation is queued when its method is called; the
/// future only waits for it.
pub trait SuiteOverlayWindow: Send + Sync {
    /// Create the hidden window (and start loading it) if it does not exist.
    fn create(&self);
    fn open(&self) -> BoxFuture<'static, ()>;
    fn close(&self, options: Option<CloseOptions>) -> BoxFuture<'static, ()>;
    fn toggle(&self) -> BoxFuture<'static, ()>;
    fn state(&self) -> OverlayState;
    fn window(&self) -> Option<BrowserWindow>;
    /// Resume a program the overlay paused (quitting PlayOut), leaving the overlay as it is.
    fn release_pause(&self) -> BoxFuture<'static, ()>;
    /// Take over a pause the last run left behind (paused.json) and resume it.
    fn adopt_paused(&self, record: PausedRecord) -> BoxFuture<'static, ()>;
    /// Run `work` with the program the overlay paused running again, then pause it again if the overlay is still
    /// open.
    fn while_running(&self, work: BoxFuture<'static, ()>) -> BoxFuture<'static, ()>;
    /// The overlay's own native handle, or `None` before it exists.
    fn hwnd(&self) -> Option<String>;
    /// The monitor (`\\.\DISPLAYn`) the overlay last opened on; `None` before the first open.
    fn monitor(&self) -> Option<String>;
    fn dispose(&self);
}

impl SuiteOverlayWindow for OverlayWindow {
    fn create(&self) {
        OverlayWindow::create(self);
    }

    fn open(&self) -> BoxFuture<'static, ()> {
        OverlayWindow::open(self).boxed()
    }

    fn close(&self, options: Option<CloseOptions>) -> BoxFuture<'static, ()> {
        OverlayWindow::close(self, options).boxed()
    }

    fn toggle(&self) -> BoxFuture<'static, ()> {
        OverlayWindow::toggle(self).boxed()
    }

    fn state(&self) -> OverlayState {
        OverlayWindow::state(self)
    }

    fn window(&self) -> Option<BrowserWindow> {
        OverlayWindow::window(self)
    }

    fn release_pause(&self) -> BoxFuture<'static, ()> {
        OverlayWindow::release_pause(self).boxed()
    }

    fn adopt_paused(&self, record: PausedRecord) -> BoxFuture<'static, ()> {
        OverlayWindow::adopt_paused(self, record).boxed()
    }

    fn while_running(&self, work: BoxFuture<'static, ()>) -> BoxFuture<'static, ()> {
        OverlayWindow::while_running(self, move || work).boxed()
    }

    fn hwnd(&self) -> Option<String> {
        OverlayWindow::hwnd(self)
    }

    fn monitor(&self) -> Option<String> {
        OverlayWindow::monitor(self)
    }

    fn dispose(&self) {
        OverlayWindow::dispose(self);
    }
}

/// The home button as the suite uses it (`HomeButtonService`).
pub trait SuiteHome: Send + Sync {
    fn start(&self);
    fn status(&self) -> HomeButtonStatus;
    fn start_capture(&self);
    fn stop_capture(&self);
    /// A session started or ended (the Game Bar override follows it).
    fn session_changed(&self);
    /// Resolves when the override changes queued so far are done.
    fn idle(&self) -> BoxFuture<'static, ()>;
    fn dispose(&self);
}

impl SuiteHome for HomeButtonService {
    fn start(&self) {
        HomeButtonService::start(self);
    }

    fn status(&self) -> HomeButtonStatus {
        HomeButtonService::status(self)
    }

    fn start_capture(&self) {
        HomeButtonService::start_capture(self);
    }

    fn stop_capture(&self) {
        HomeButtonService::stop_capture(self);
    }

    fn session_changed(&self) {
        HomeButtonService::session_changed(self);
    }

    fn idle(&self) -> BoxFuture<'static, ()> {
        HomeButtonService::idle(self).boxed()
    }

    fn dispose(&self) {
        HomeButtonService::dispose(self);
    }
}

/// The touch swipe watcher as the suite uses it (`TouchSwipeWatcher`).
pub trait SuiteTouchSwipe: Send + Sync {
    /// Run while `wanted` is true (no-op when already so).
    fn set(&self, wanted: bool);
    fn dispose(&self);
}

/// What `createTouchSwipeWatcher` is given.
#[derive(Clone)]
pub struct TouchSwipeWiring {
    pub log: Logger,
    pub on_swipe: Arc<dyn Fn() + Send + Sync>,
}

/// The performance service as the suite uses it (`PerformanceService`).
#[async_trait]
pub trait SuitePerformance: Send + Sync + 'static {
    fn start(&self);
    /// `for_game`: `None` not given, `Some(None)` clears the game's own profile.
    async fn apply(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> anyhow::Result<PerformanceStatus>;
    async fn remove_helper(&self) -> anyhow::Result<PerformanceStatus>;
    /// After the PC wakes: write the watts again.
    async fn resume(&self) -> anyhow::Result<()>;
    /// Stops the timers and puts Windows back as it was before PlayOut changed it.
    async fn dispose(&self) -> anyhow::Result<()>;
}

/// What `createPerformanceService` is given.
#[derive(Clone)]
pub struct PerformanceWiring {
    pub settings: Arc<SettingsStore>,
    pub library: Arc<dyn OverlaySuiteLibrary>,
    pub launcher: Arc<dyn LauncherService>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    /// PlayOut's data folder: performance\before.json and the helper downloads go under it.
    pub data_dir: PathBuf,
    pub set_power_mode: SetPowerModeFn,
}

/// "Free up memory while PlayOut is running" as the suite uses it (`MemoryService`).
#[async_trait]
pub trait SuiteMemory: Send + Sync + 'static {
    fn start(&self);
    /// The PC goes to sleep: nothing runs until resume().
    fn suspend(&self);
    fn resume(&self);
    async fn dispose(&self) -> anyhow::Result<()>;
}

/// What `createMemoryService` is given.
// PORT-NOTE: the original passed `helper: () => (inSession() ? performance.memoryHelper() : null)` and
// `systemTier: () => performance.memoryTier()`. The helper's type belongs to the performance service, so the parts
// put those two closures together from `performance` and `in_session`: the power helper frees memory system-wide
// only while `in_session()` answers true.
pub struct MemoryWiring<P: OverlaySuiteParts> {
    pub settings: Arc<SettingsStore>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    pub launcher: Arc<dyn LauncherService>,
    pub library: Arc<dyn OverlaySuiteLibrary>,
    pub native: Arc<dyn NativeOps>,
    pub performance: Arc<P::Performance>,
    /// The power helper frees memory system-wide only during a session; outside one PlayOut's own trim runs alone.
    pub in_session: BoolFn,
    /// PlayOut's own image names besides playout.exe (the packaged exe's name).
    pub own_names: Vec<String>,
}

/// What `createRtssService` is given (`helper: () => performance.rtssHelper()` is put together by the parts).
pub struct RtssWiring<P: OverlaySuiteParts> {
    pub native: Arc<dyn NativeOps>,
    pub performance: Arc<P::Performance>,
    pub log: Logger,
}

/// The overlay's extra tiles as the suite uses them (`OverlayExtras`).
#[async_trait]
pub trait SuiteExtras: Send + Sync + 'static {
    fn start(&self);
    /// suite.set_display_mode calls this after a successful change (sync re-applies).
    async fn display_changed(&self) -> anyhow::Result<()>;
    /// Before the power helper is removed: every RivaTuner profile PlayOut changed is put back through it.
    async fn before_helper_removed(&self);
    async fn dispose(&self) -> anyhow::Result<()>;
}

/// `T` or `Result<T>` as a `Result<T>`: the parts forward to services whose methods answer either way.
trait Settle<T> {
    fn settle(self) -> anyhow::Result<T>;
}

impl<T> Settle<T> for T {
    fn settle(self) -> anyhow::Result<T> {
        Ok(self)
    }
}

impl<T, E: Into<anyhow::Error>> Settle<T> for Result<T, E> {
    fn settle(self) -> anyhow::Result<T> {
        self.map_err(Into::into)
    }
}

#[async_trait]
impl SuiteExtras for OverlayExtras {
    fn start(&self) {
        OverlayExtras::start(self);
    }

    async fn display_changed(&self) -> anyhow::Result<()> {
        OverlayExtras::display_changed(self).await.settle()
    }

    async fn before_helper_removed(&self) {
        OverlayExtras::before_helper_removed(self).await;
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        OverlayExtras::dispose(self).await.settle()
    }
}

/// The modules the suite is made of: one method for each `createFoo(deps)` of the original, called once, in this
/// order, while the suite is created. The app's are [`RealOverlaySuiteParts`]; tests pass fakes.
pub trait OverlaySuiteParts: Sized + Send + Sync + 'static {
    type Performance: SuitePerformance;
    type Memory: SuiteMemory;
    type Extras: SuiteExtras;

    /// `createNativeOps`.
    fn native(&self, deps: NativeOpsDeps) -> Arc<dyn NativeOps>;
    /// `createPadReader`.
    fn pads(&self, deps: PadReaderDeps) -> Arc<dyn SuitePads>;
    /// `createIngameOverlay` (only with `ingame_dir`).
    fn ingame(&self, wiring: IngameWiring) -> Arc<dyn SuiteIngame>;
    /// `createOverlayWindow`.
    fn overlay_window(&self, deps: OverlayWindowDeps) -> Arc<dyn SuiteOverlayWindow>;
    /// `createHomeButtonService`.
    fn home(&self, deps: HomeButtonServiceDeps) -> Arc<dyn SuiteHome>;
    /// `createTouchSwipeWatcher`.
    fn touch_swipe(&self, wiring: TouchSwipeWiring) -> Arc<dyn SuiteTouchSwipe>;
    /// `createPerformanceService`.
    fn performance(&self, wiring: PerformanceWiring) -> Arc<Self::Performance>;
    /// `createMemoryService`.
    fn memory(&self, wiring: MemoryWiring<Self>) -> Arc<Self::Memory>;
    /// `createRtssService`, as the extras take it.
    fn rtss(&self, wiring: RtssWiring<Self>) -> Arc<dyn OverlayExtrasRtss>;
    /// The performance service as the extras take it (`Pick<PerformanceService, 'status' | 'rtssHelper' |
    /// 'refresh'>`).
    fn extras_performance(
        &self,
        performance: &Arc<Self::Performance>,
    ) -> Arc<dyn OverlayExtrasPerformance>;
    /// `createOverlayExtras`.
    fn extras(&self, deps: OverlayExtrasDeps) -> Arc<Self::Extras>;
}

// ---------------------------------------------------------------------------------------------------------------
// The suite's own pieces
// ---------------------------------------------------------------------------------------------------------------

/// Runs the suite's `void promise` calls and timers.
#[derive(Clone)]
struct Spawner {
    runtime: Option<Handle>,
    log: Logger,
}

impl Spawner {
    fn new(log: Logger) -> Self {
        Spawner {
            runtime: Handle::try_current().ok(),
            log,
        }
    }

    /// Run `future` on the suite's runtime; `None` (and nothing runs) when there is none.
    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) -> Option<JoinHandle<()>> {
        match self.runtime.clone().or_else(|| Handle::try_current().ok()) {
            Some(runtime) => {
                Some(runtime.spawn(crate::main_process::log_panic(self.log.clone(), future)))
            }
            None => {
                self.log.error("overlay: no async runtime to run a call on");
                None
            }
        }
    }

    /// A spawned task can run before the code that spawned it goes on (a runtime with several threads).
    fn parallel(&self) -> bool {
        self.runtime
            .clone()
            .or_else(|| Handle::try_current().ok())
            .is_some_and(|runtime| runtime.runtime_flavor() != RuntimeFlavor::CurrentThread)
    }
}

/// Whether a session runs: a game PlayOut launched, or a stream PlayOut started.
struct Session {
    launcher: Arc<dyn LauncherService>,
    /// A game PlayOut launched runs: from the session events, else (before the first one) the launcher.
    game_running: Mutex<Option<bool>>,
    /// A stream PlayOut started (Moonlight, streaming_service.rs) is connecting or playing. It counts as a session
    /// for the overlay, the Home button, touch swipe and the Game Bar override: the remote game is PlayOut's own.
    /// Power profiles and the frame limit stay with local games (the game runs on the host).
    streaming: AtomicBool,
}

impl Session {
    fn in_session(&self) -> bool {
        let known = *self.game_running.lock();
        known.unwrap_or_else(|| self.launcher.running().is_some())
            || self.streaming.load(Ordering::SeqCst)
    }
}

/// Where the paused program is recorded (userData\overlay\paused.json): a program left paused by a crash or a forced
/// quit runs again at the next start.
pub struct PausedFileStore {
    file: PathBuf,
}

impl PausedFileStore {
    pub fn new(file: impl Into<PathBuf>) -> Self {
        PausedFileStore { file: file.into() }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }
}

#[async_trait]
impl PausedStore for PausedFileStore {
    async fn save(&self, record: Option<PausedRecord>) -> anyhow::Result<()> {
        let Some(record) = record else {
            // `rm(file, { force: true })`: a file that is not there is no failure.
            return match tokio::fs::remove_file(&self.file).await {
                Err(err) if !crate::util::fs::is_missing(&err) => Err(err.into()),
                _ => Ok(()),
            };
        };
        if let Some(dir) = self.file.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&self.file, serde_json::to_string(&record)?).await?;
        Ok(())
    }
}

/// `Number.isSafeInteger(value)`, as the integer.
fn safe_integer(value: Option<&Value>) -> Option<i64> {
    let n = value?.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER).then_some(n as i64)
}

/// `String(value ?? '')` for a value read from JSON.
fn js_string_or_empty(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER => (f as i64).to_string(),
            _ => n.to_string(),
        },
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| js_string_or_empty(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// `path.win32.basename(path)`: the last part of a Windows path, written with either separator.
fn win32_basename(path: &str) -> &str {
    let bytes = path.as_bytes();
    // A drive prefix is not part of the name ("C:game.exe" is game.exe).
    let rest = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &path[2..]
    } else {
        path
    };
    let trimmed = rest.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(at) => &trimmed[at + 1..],
        None => trimmed,
    }
}

/// The native host's media calls as the media service takes them.
struct NativeMedia(Arc<dyn NativeOps>);

#[async_trait]
impl MediaNative for NativeMedia {
    async fn media_session(&self) -> anyhow::Result<Option<MediaSession>> {
        Ok(self.0.media_session().await)
    }

    async fn media_control(&self, action: MediaAction) -> anyhow::Result<()> {
        self.0.media_control(action).await;
        Ok(())
    }
}

/// The native host as the overlay window takes it: its own foreground, focus and restore, and the overlay's share of
/// the pause (pause_owners.rs).
struct OverlayWindowNative {
    native: Arc<dyn NativeOps>,
    pause_process: PauseProcess,
}

#[async_trait]
impl OverlayNative for OverlayWindowNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        self.native.foreground().await
    }

    async fn focus(&self, hwnd: &str) -> bool {
        self.native.focus(hwnd).await
    }

    async fn restore(&self, hwnd: &str) {
        self.native.restore(hwnd).await;
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        (self.pause_process)(pid, pause, created).await
    }
}

/// The window in front, and freezing a process (Enhanced Sleep/Wake). Its freeze and the overlay's pause share one
/// suspend per process (pause_owners.rs).
#[derive(Clone)]
pub struct OverlaySuiteNative {
    native: Arc<dyn NativeOps>,
    pause_process: PauseProcess,
}

impl OverlaySuiteNative {
    /// The foreground window; `None` when there is none or it could not be read.
    pub async fn foreground(&self) -> Option<ForegroundWindow> {
        self.native.foreground().await
    }

    /// Pause (suspend) or resume a process for Enhanced Sleep/Wake ('sleep' among the pause's owners).
    pub async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        (self.pause_process)(pid, pause, created).await
    }

    /// The same call as a [`PauseProcess`].
    pub fn pause_process_fn(&self) -> PauseProcess {
        self.pause_process.clone()
    }
}

/// The overlay window, once it exists: what the in-game overlay and the Home button are given before it does.
// Held weakly: the overlay window holds the in-game overlay, which watches the foreground through this.
type OverlaySlot = Arc<OnceLock<Weak<dyn SuiteOverlayWindow>>>;

fn slot_overlay(slot: &OverlaySlot) -> Option<Arc<dyn SuiteOverlayWindow>> {
    slot.get().and_then(Weak::upgrade)
}

fn no_refocus() -> Option<CloseOptions> {
    Some(CloseOptions {
        refocus: Some(false),
    })
}

/// While the in-game overlay is shown: it closes when the game loses the foreground (Alt+Tab) or ends.
struct ForegroundWatch {
    ingame: Arc<dyn SuiteIngame>,
    native: Arc<dyn NativeOps>,
    overlay: OverlaySlot,
    log: Logger,
    spawner: Spawner,
    timer: Mutex<Option<JoinHandle<()>>>,
}

impl ForegroundWatch {
    fn stop(&self) {
        if let Some(timer) = self.timer.lock().take() {
            timer.abort();
        }
    }

    fn start(self: &Arc<Self>) {
        self.stop();
        let me = Arc::downgrade(self);
        let timer = self.spawner.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(INGAME_FOREGROUND_POLL_MS)).await;
                let Some(watch) = me.upgrade() else { return };
                if !watch.ingame.active() {
                    // The timer is this task: forgotten, it ends here.
                    watch.timer.lock().take();
                    return;
                }
                let pid = watch.ingame.active_pid();
                // Not waited for: the next check comes a second later whatever this one takes.
                let reading = watch.clone();
                watch.spawner.spawn(async move {
                    let Some(fg) = reading.native.foreground().await else {
                        return;
                    };
                    if !reading.ingame.active()
                        || reading.ingame.active_pid() != pid
                        || Some(fg.pid) == pid
                    {
                        return;
                    }
                    reading.log.info(format!(
                        "in-game overlay: the game lost the foreground to {}; closing",
                        if fg.exe.is_empty() { &fg.hwnd } else { &fg.exe }
                    ));
                    reading.stop();
                    if let Some(overlay) = slot_overlay(&reading.overlay) {
                        let closing = overlay.close(no_refocus());
                        reading.spawner.spawn(closing);
                    }
                });
            }
        });
        *self.timer.lock() = timer;
    }
}

fn emit_pads(events: &EventBus, pads: Vec<PadInfo>) {
    // PORT-NOTE: the original caught a failing broadcast here; the event bus keeps one from its callers itself.
    events.emit(PlayOutEvent::OverlayPad(OverlayPadState { pads }));
}

/// The in-game overlay as the overlay window takes it: the pads go to its page while it is shown, and the foreground
/// is watched.
pub struct IngameForWindow {
    ingame: Arc<dyn SuiteIngame>,
    watch: Arc<ForegroundWatch>,
    pads: Arc<dyn SuitePads>,
    events: Arc<EventBus>,
    spawner: Spawner,
}

#[async_trait]
impl OverlayIngame for IngameForWindow {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> anyhow::Result<bool> {
        let ok = self.ingame.try_open(target, fg, options).await?;
        if ok {
            // The in-game page has no focus and cannot read the pads itself: they are sent while it is shown. The
            // first snapshot goes after the 'overlay:state' the open sends (the page forgets its pads on that
            // event).
            // PORT-NOTE: `setImmediate` was enough for that in JavaScript, and a yield is on a single thread. With
            // several, this task could overtake the open, so there it waits for that event itself.
            let opened = self.spawner.parallel().then(|| {
                let (tell, told) = tokio::sync::oneshot::channel::<()>();
                let tell = Mutex::new(Some(tell));
                let off = self
                    .events
                    .on(PlayOutEventName::OverlayState, move |event| {
                        if matches!(event, PlayOutEvent::OverlayState(state) if state.open) {
                            if let Some(tell) = tell.lock().take() {
                                let _ = tell.send(());
                            }
                        }
                    });
                (off, told)
            });
            let (ingame, pads, events) =
                (self.ingame.clone(), self.pads.clone(), self.events.clone());
            self.spawner.spawn(async move {
                match opened {
                    Some((off, told)) => {
                        let wait = Duration::from_millis(OPEN_STATE_WAIT_MS);
                        let _ = tokio::time::timeout(wait, told).await;
                        off();
                    }
                    None => tokio::task::yield_now().await,
                }
                if ingame.active() {
                    emit_pads(&events, pads.pads());
                }
            });
            self.watch.start();
        }
        Ok(ok)
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.watch.stop();
        self.ingame.close().await
    }

    fn active(&self) -> bool {
        self.ingame.active()
    }
}

/// What the controller reader and the overlay window were last set up for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Applied {
    home: bool,
    window: bool,
    game_bar: bool,
}

#[derive(Default)]
struct State {
    applied: Option<Applied>,
    /// What start() subscribed to.
    offs: Vec<Unsubscribe>,
}

struct Inner {
    settings: Arc<SettingsStore>,
    launcher: Arc<dyn LauncherService>,
    events: Arc<EventBus>,
    stop_game: Option<StopGameFn>,
    main_window: OverlaySuiteDepsMainWindow,
    log: Logger,
    spawner: Spawner,
    session: Arc<Session>,
    native: Arc<dyn NativeOps>,
    pads: Arc<dyn SuitePads>,
    paused_store: Arc<PausedFileStore>,
    ingame: Option<Arc<dyn SuiteIngame>>,
    watch: Option<Arc<ForegroundWatch>>,
    overlay: Arc<dyn SuiteOverlayWindow>,
    home: Arc<dyn SuiteHome>,
    touch_swipe: Arc<dyn SuiteTouchSwipe>,
    performance: Arc<dyn SuitePerformance>,
    memory: Arc<dyn SuiteMemory>,
    extras: Arc<dyn SuiteExtras>,
    intel: Arc<dyn IntelGraphics>,
    state: Mutex<State>,
}

/// Game Bar is closed whenever it starts while the home button keeps it off (Settings › Controls), only during a
/// session: outside one Game Bar is the user's own (the home button service puts its settings back then too).
fn close_game_bar(settings: &Settings, session: &Session) -> bool {
    settings.input.home_button_enabled
        && settings.input.home_override_game_bar
        && session.in_session()
}

/// The overlay's monitor, or the one the foreground window is on before the overlay first opened.
async fn monitor_device(
    native: &dyn NativeOps,
    overlay: Option<&dyn SuiteOverlayWindow>,
) -> Option<String> {
    if let Some(known) = overlay
        .and_then(|overlay| overlay.monitor())
        .filter(|known| !known.is_empty())
    {
        return Some(known);
    }
    let fg = native.foreground().await?;
    fg.monitor
        .map(|monitor| monitor.device)
        .filter(|device| !device.is_empty())
}

async fn read_display(
    native: &dyn NativeOps,
    overlay: Option<&dyn SuiteOverlayWindow>,
    log: &Logger,
) -> Option<DisplayStatus> {
    let device = monitor_device(native, overlay).await?;
    match native.display_modes(&device).await {
        Ok(modes) => Some(DisplayStatus {
            name: device,
            current: modes.current,
            modes: modes.modes,
        }),
        Err(err) => {
            log.warn_with("display modes could not be read", format!("{err:#}"));
            None
        }
    }
}

/// Outside a session the Home button brings PlayOut forward when that interferes with nothing: PlayOut minimized or
/// in the tray, or in front of it only PlayOut itself, the desktop or the shell, or a program's ordinary window. Over
/// another program's full-screen window (a game started elsewhere) it does nothing, so that game keeps the screen.
async fn bring_play_out_forward(
    main_window: OverlaySuiteDepsMainWindow,
    native: Arc<dyn NativeOps>,
    overlay: OverlaySlot,
    log: Logger,
) {
    if main_window.is_out_of_sight() {
        (main_window.show)();
        return;
    }
    let Some(fg) = native.foreground().await else {
        return;
    };
    let program = win32_basename(&fg.exe);
    let own = |hwnd: Option<String>| hwnd.as_deref() == Some(fg.hwnd.as_str());
    let ours = own((main_window.hwnd)())
        || own(slot_overlay(&overlay).and_then(|overlay| overlay.hwnd()))
        || is_shell_program(program);
    if !ours && (fg.fullscreen || fg.exclusive) {
        log.info(format!(
            "home button: {} is full screen; PlayOut stays behind it",
            if program.is_empty() {
                "a program"
            } else {
                program
            }
        ));
        return;
    }
    (main_window.show)();
}

impl Inner {
    fn in_session(&self) -> bool {
        self.session.in_session()
    }

    /// The controller reader runs only while the home button is on. The hidden overlay window also hosts the local
    /// music player, so it exists while the home button is on or a music folder is chosen. Only a change of those
    /// settings acts (the last applied values are kept): any other settings change must not restart a reader that
    /// gave up (it would respawn PowerShell on every save). `force` re-applies them anyway (start, and resume after
    /// sleep stopped the reader).
    fn sync_enabled(&self, settings: &Settings, force: bool) {
        // The reader also runs for the on-screen keyboard's buttons, with the home button off.
        let home = settings.input.home_button_enabled || !settings.input.keyboard_combo.is_empty();
        let window = settings.input.home_button_enabled
            || settings
                .music
                .folder
                .as_ref()
                .is_some_and(|folder| !folder.is_empty());
        let game_bar = close_game_bar(settings, &self.session);
        let next = Applied {
            home,
            window,
            game_bar,
        };
        let prev = {
            let mut state = self.state.lock();
            let prev = state.applied;
            if !force && prev == Some(next) {
                return;
            }
            state.applied = Some(next);
            prev
        };
        if force || prev.map(|p| p.home) != Some(home) || prev.map(|p| p.game_bar) != Some(game_bar)
        {
            if !home {
                self.pads.stop();
            } else {
                // A running reader is started again to pick up whether to close Game Bar.
                if prev.is_some_and(|p| p.home && p.game_bar != game_bar) {
                    self.pads.stop();
                }
                self.pads.start();
            }
        }
        if window {
            self.overlay.create();
        }
    }

    /// A swipe opens the overlay only while a game runs and the setting is on (Settings › Controls).
    fn sync_touch_swipe(&self, settings: &Settings) {
        self.touch_swipe
            .set(settings.input.touch_swipe_overlay && self.in_session());
    }

    /// The sessions say when a game starts and ends (the launcher may not have caught up when they fire).
    fn session_changed(&self) {
        let settings = self.settings.get();
        self.sync_touch_swipe(&settings);
        // Game Bar is kept off during the session (its settings, and closing it in the controller reader).
        self.sync_enabled(&settings, false);
        self.home.session_changed();
        // The overlay belongs to the session: one still open (or still opening) over the game that ended closes.
        // Always asked: close() runs after an open under way and does nothing when nothing is open.
        if !self.in_session() {
            self.spawner.spawn(self.overlay.close(no_refocus()));
        }
    }

    /// A program left paused by a crash or a forced quit runs again (only that very process: its start time matches).
    /// The overlay takes the record over, so it keeps it until the resume settles and never pauses anything over it.
    async fn resume_left_paused(self: Arc<Self>) {
        let Ok(bytes) = tokio::fs::read(self.paused_store.file()).await else {
            return;
        };
        // Bytes that are not UTF-8 become replacement characters, as reading it as 'utf8' did.
        let Ok(record) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&bytes)) else {
            return;
        };
        let pid = safe_integer(record.get("pid"));
        let created = safe_integer(record.get("created"));
        if let (Some(pid), Some(created)) = (pid, created) {
            let program = js_string_or_empty(record.get("program"));
            self.log.info(format!(
                "resuming {} ({pid}), left paused by the last run",
                match record.get("program") {
                    None => "undefined",
                    Some(Value::Null) => "null",
                    Some(_) => program.as_str(),
                }
            ));
            self.overlay
                .adopt_paused(PausedRecord {
                    pid,
                    created,
                    program,
                })
                .await;
            return;
        }
        let _ = self.paused_store.save(None).await;
    }

    fn is_play_out_window(&self, hwnd: &str) -> bool {
        (self.main_window.hwnd)().as_deref() == Some(hwnd)
            || self.overlay.hwnd().as_deref() == Some(hwnd)
    }
}

/// The display scale factor of the monitor the game is on (the in-game overlay renders at it).
fn display_scale(screen: &dyn Host, fg: &ForegroundWindow) -> f64 {
    let rect = fg.monitor.as_ref().map_or(fg.rect, |monitor| monitor.rect);
    // Electron has screenToDipRect on Windows only; elsewhere the rectangle is taken as it is.
    let dip = if cfg!(windows) {
        screen.screen_to_dip_rect(rect.into())
    } else {
        rect.into()
    };
    let scale = screen.display_matching(dip).scale_factor;
    // `scaleFactor || 1`.
    if scale.is_nan() || scale == 0.0 {
        1.0
    } else {
        scale
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The suite
// ---------------------------------------------------------------------------------------------------------------

pub struct OverlaySuite<P: OverlaySuiteParts = RealOverlaySuiteParts> {
    pub performance: Arc<P::Performance>,
    /// "Free up memory while PlayOut is running" (Settings › System; performance/memory).
    pub memory: Arc<P::Memory>,
    pub media: Arc<MediaService>,
    /// The extra tiles: frame limit, sync, performance overlay, Auto HDR, CPU boost, live stats (extras.rs).
    pub extras: Arc<P::Extras>,
    /// The Intel graphics driver's Endurance Gaming (main/intel; the tile hides on PCs without the driver).
    pub intel: Arc<dyn IntelGraphics>,
    native: OverlaySuiteNative,
    inner: Arc<Inner>,
}

/// The suite over the real modules.
pub fn create_overlay_suite(deps: OverlaySuiteDeps) -> OverlaySuite {
    create_overlay_suite_with(deps, RealOverlaySuiteParts)
}

/// The suite over `parts` (tests pass fakes).
pub fn create_overlay_suite_with<P: OverlaySuiteParts>(
    deps: OverlaySuiteDeps,
    parts: P,
) -> OverlaySuite<P> {
    let log = (deps.log)("overlay");
    let spawner = Spawner::new(log.clone());
    let session = Arc::new(Session {
        launcher: deps.launcher.clone(),
        game_running: Mutex::new(None),
        streaming: AtomicBool::new(false),
    });
    let in_session: BoolFn = {
        let session = session.clone();
        Arc::new(move || session.in_session())
    };
    // Its PowerShell host (with compiled C#) closes after 10 minutes unused, but never during a session: opening the
    // overlay, the Home button's foreground reads and the sleep freeze must not wait for it to start again.
    let native = parts.native(NativeOpsDeps {
        log: (deps.log)("native"),
        runner: None,
        idle_ms: Some(NATIVE_IDLE_MS),
        keep_warm: Some(in_session.clone()),
    });
    let pads = parts.pads(PadReaderDeps {
        log: (deps.log)("pads"),
        sdl_dir: {
            let candidates = deps.sdl_candidates.clone();
            Arc::new(move || sdl_dir_for(&candidates()))
        },
        close_game_bar: Some({
            let (settings, session) = (deps.settings.clone(), session.clone());
            Arc::new(move || close_game_bar(&settings.get(), &session))
        }),
        spawn: None,
    });
    // The overlay's pause and Enhanced Sleep/Wake's freeze can want the same game suspended at once.
    let pauses = create_pause_owners(pause_process_of(native.clone()));
    let paused_store = Arc::new(PausedFileStore::new(
        deps.user_data.join("overlay").join("paused.json"),
    ));

    // Games as the library shows them (tag edits applied), as Filters > Online Multiplayer sees them.
    let shown_game: Arc<dyn Fn(&str) -> Option<Game> + Send + Sync> = {
        let library = deps.library.clone();
        Arc::new(move |id: &str| library.get_game_view(id))
    };
    let shown_games: Arc<dyn Fn() -> Vec<Game> + Send + Sync> = {
        let library = deps.library.clone();
        Arc::new(move || {
            library
                .view_games()
                .or_else(|| library.games())
                .unwrap_or_default()
        })
    };
    let running: Arc<dyn Fn() -> Option<RunningGame> + Send + Sync> = {
        let launcher = deps.launcher.clone();
        Arc::new(move || launcher.running())
    };

    let overlay_slot: OverlaySlot = Arc::new(OnceLock::new());

    // The in-game overlay (ingame/): over a game in true exclusive full screen the overlay is drawn inside the game.
    let ingame: Option<Arc<dyn SuiteIngame>> = deps.ingame_dir.clone().map(|helper_dir| {
        parts.ingame(IngameWiring {
            log: deps.log.clone(),
            settings: deps.settings.clone(),
            running: running.clone(),
            game: shown_game.clone(),
            games: shown_games.clone(),
            running_images: deps.running_images.clone(),
            helper_dir,
            load: {
                let load = deps.load_overlay.clone();
                Arc::new(move |win: &BrowserWindow| {
                    let mut query = IndexMap::new();
                    query.insert("ingame".to_string(), "1".to_string());
                    load(win, Some(query))
                })
            },
            scale_factor: {
                let screen = deps.screen.clone();
                Arc::new(move |fg: &ForegroundWindow| display_scale(&*screen, fg))
            },
            pads: {
                let pads = pads.clone();
                Arc::new(move || pads.pads())
            },
            // Shown as a toast in the main window (state/ingame_notice.rs).
            notify: {
                let events = deps.events.clone();
                Arc::new(move |game_id: &str, title: &str, message: &str| {
                    events.emit(PlayOutEvent::OverlayIngameNotice(
                        OverlayIngameNoticePayload {
                            game_id: game_id.to_string(),
                            title: title.to_string(),
                            message: message.to_string(),
                        },
                    ));
                })
            },
        })
    });
    let watch = ingame.as_ref().map(|ingame| {
        Arc::new(ForegroundWatch {
            ingame: ingame.clone(),
            native: native.clone(),
            overlay: overlay_slot.clone(),
            log: log.clone(),
            spawner: spawner.clone(),
            timer: Mutex::new(None),
        })
    });
    let ingame_for_window: Option<Arc<dyn OverlayIngame>> = match (&ingame, &watch) {
        (Some(ingame), Some(watch)) => Some(Arc::new(IngameForWindow {
            ingame: ingame.clone(),
            watch: watch.clone(),
            pads: pads.clone(),
            events: deps.events.clone(),
            spawner: spawner.clone(),
        })),
        _ => None,
    };
    if let (Some(ingame), Some(watch)) = (&ingame, &watch) {
        let (watch, overlay, spawner) =
            (Arc::downgrade(watch), overlay_slot.clone(), spawner.clone());
        // Kept for as long as the in-game overlay lives (the original never unsubscribed either).
        let _off = ingame.on_ended(Arc::new(move |_why: &str| {
            if let Some(watch) = watch.upgrade() {
                watch.stop();
            }
            if let Some(overlay) = slot_overlay(&overlay) {
                spawner.spawn(overlay.close(no_refocus()));
            }
        }));
    }

    let is_play_out_window: Arc<dyn Fn(&str) -> bool + Send + Sync> = {
        let (main_window, overlay) = (deps.main_window.clone(), overlay_slot.clone());
        Arc::new(move |hwnd: &str| {
            (main_window.hwnd)().as_deref() == Some(hwnd)
                || slot_overlay(&overlay)
                    .and_then(|overlay| overlay.hwnd())
                    .as_deref()
                    == Some(hwnd)
        })
    };
    let overlay = parts.overlay_window(OverlayWindowDeps {
        ingame: ingame_for_window,
        log: log.clone(),
        load: {
            let load = deps.load_overlay.clone();
            Arc::new(
                move |win: Arc<dyn OverlayWin>| -> BoxFuture<'static, anyhow::Result<()>> {
                    match win.browser_window() {
                        Some(window) => load(&window, None),
                        None => {
                            async { Err(anyhow::anyhow!("the overlay window has no page to load")) }
                                .boxed()
                        }
                    }
                },
            )
        },
        native: Arc::new(OverlayWindowNative {
            native: native.clone(),
            pause_process: pauses.owner("overlay"),
        }),
        pause_game: Some({
            let settings = deps.settings.clone();
            Arc::new(move || settings.get().input.home_pause_game)
        }),
        running_images: deps.running_images.clone(),
        // An All Competitive game is never paused (as one under anti-cheat).
        pause_blocked_by: Some({
            let (running, shown_game, shown_games) =
                (running.clone(), shown_game.clone(), shown_games.clone());
            Arc::new(move |target: &PauseBlockedTarget| {
                let game = running().and_then(|running| shown_game(&running.game_id));
                Ok(competitive_under(
                    &CompetitiveTarget {
                        program: target.program.clone(),
                        exe: target.exe.clone(),
                    },
                    game.as_ref(),
                    || shown_games(),
                ))
            })
        }),
        paused_store: Some(paused_store.clone()),
        sleep: None,
        own_pid: None,
        screen: Arc::new(HostScreen(deps.screen.clone())),
        events: deps.events.clone(),
        running: {
            let running = running.clone();
            Arc::new(move || running().map(|running| running.game_id))
        },
        is_play_out_window,
        create_window: None,
        is_app_url: None,
    });
    let _ = overlay_slot.set(Arc::downgrade(&overlay));

    let on_home: Arc<dyn Fn() + Send + Sync> = {
        let (session, slot, spawner, main_window, native, log) = (
            session.clone(),
            overlay_slot.clone(),
            spawner.clone(),
            deps.main_window.clone(),
            native.clone(),
            log.clone(),
        );
        Arc::new(move || {
            let overlay = slot_overlay(&slot);
            // Outside a session (no game PlayOut launched runs) the overlay never opens, over another program or a
            // game started elsewhere: the Home button brings PlayOut forward instead (also from the tray). An
            // overlay still open (the game ended under it) closes. In a game (PlayOut minimizes itself when one
            // starts) it opens the overlay.
            if !session.in_session() {
                // close() waits for an open still under way and does nothing when the overlay is closed.
                if let Some(overlay) = &overlay {
                    spawner.spawn(overlay.close(no_refocus()));
                }
                spawner.spawn(bring_play_out_forward(
                    main_window.clone(),
                    native.clone(),
                    slot.clone(),
                    log.clone(),
                ));
                return;
            }
            if let Some(overlay) = overlay {
                spawner.spawn(overlay.toggle());
            }
        })
    };
    let mut home_deps = HomeButtonServiceDeps::new(
        deps.settings.clone(),
        Arc::new(PadsForHome(pads.clone())),
        deps.events.clone(),
        (deps.log)("home-button"),
        &deps.user_data.join("home-button").to_string_lossy(),
        on_home,
    );
    home_deps.on_keyboard = Some({
        let show_keyboard = deps.show_keyboard.clone();
        Arc::new(move || {
            if let Some(show_keyboard) = &show_keyboard {
                show_keyboard();
            }
        })
    });
    home_deps.game_running = Some({
        let launcher = deps.launcher.clone();
        Arc::new(move || launcher.running().is_some())
    });
    home_deps.in_session = Some(in_session.clone());
    let home = parts.home(home_deps);

    // A swipe to the right from the left half of a touchscreen opens the overlay while a game runs (Settings ›
    // Controls). It only opens, never closes; the recognizer fires at most once a second (touch_swipe/gesture.rs).
    let touch_swipe = parts.touch_swipe(TouchSwipeWiring {
        log: (deps.log)("touch-swipe"),
        on_swipe: {
            let (session, slot, spawner) = (session.clone(), overlay_slot.clone(), spawner.clone());
            Arc::new(move || {
                let Some(overlay) = slot_overlay(&slot) else {
                    return;
                };
                if !overlay.state().open && session.in_session() {
                    spawner.spawn(overlay.open());
                }
            })
        },
    });

    let performance = parts.performance(PerformanceWiring {
        settings: deps.settings.clone(),
        library: deps.library.clone(),
        launcher: deps.launcher.clone(),
        events: deps.events.clone(),
        log: (deps.log)("performance"),
        data_dir: deps.user_data.clone(),
        set_power_mode: deps.set_power_mode.clone(),
    });

    let memory = parts.memory(MemoryWiring {
        settings: deps.settings.clone(),
        events: deps.events.clone(),
        log: (deps.log)("memory"),
        launcher: deps.launcher.clone(),
        library: deps.library.clone(),
        native: native.clone(),
        performance: performance.clone(),
        in_session: in_session.clone(),
        own_names: deps
            .self_exe
            .iter()
            .filter(|exe| !exe.is_empty())
            .cloned()
            .collect(),
    });

    let media = Arc::new(create_media_service(MediaServiceDeps {
        native: Arc::new(NativeMedia(native.clone())),
        settings: deps.settings.clone(),
        log: (deps.log)("media"),
        list_music: None,
        wait: None,
    }));

    let display: DisplayFn = {
        let (native, slot, log) = (native.clone(), overlay_slot.clone(), log.clone());
        Arc::new(move || {
            let (native, slot, log) = (native.clone(), slot.clone(), log.clone());
            async move {
                let overlay = slot_overlay(&slot);
                Ok(read_display(&*native, overlay.as_deref(), &log).await)
            }
            .boxed()
        })
    };
    let hdr_state: HdrStateFn = {
        let native = native.clone();
        Arc::new(move |device: String| {
            let native = native.clone();
            async move { native.hdr_state(&device).await }.boxed()
        })
    };
    let rtss = parts.rtss(RtssWiring {
        native: native.clone(),
        performance: performance.clone(),
        log: (deps.log)("rtss"),
    });
    let extras_launcher: Arc<dyn OverlayExtrasLauncher> = Arc::new(deps.launcher.clone());
    let extras = parts.extras(OverlayExtrasDeps {
        settings: deps.settings.clone(),
        events: (*deps.events).clone(),
        log: (deps.log)("overlay-extras"),
        launcher: extras_launcher,
        overlay: {
            let slot = overlay_slot.clone();
            Arc::new(move || slot_overlay(&slot).map_or(CLOSED_STATE, |overlay| overlay.state()))
        },
        performance: parts.extras_performance(&performance),
        rtss,
        display,
        hdr_state,
        auto_hdr: create_auto_hdr(AutoHdrDeps {
            run: Arc::new(reg_command),
            read: None,
        }),
        store: create_game_extras_store(deps.user_data.join("overlay").join("game-extras.json")),
        system: deps.system.clone(),
        self_exe: deps.self_exe.clone(),
        rtss_tiles: None,
        osd_tile: None,
        run: None,
        set_interval: None,
        clear_interval: None,
        now: None,
    });

    let intel: Arc<dyn IntelGraphics> = deps.intel.clone().unwrap_or_else(|| {
        Arc::new(create_intel_graphics(CreateIntelGraphicsOptions {
            log: (deps.log)("intel"),
            runner: None,
        }))
    });

    let suite_native = OverlaySuiteNative {
        native: native.clone(),
        pause_process: pauses.owner("sleep"),
    };
    let inner = Arc::new(Inner {
        settings: deps.settings.clone(),
        launcher: deps.launcher.clone(),
        events: deps.events.clone(),
        stop_game: deps.stop_game.clone(),
        main_window: deps.main_window.clone(),
        log,
        spawner,
        session,
        native,
        pads,
        paused_store,
        ingame,
        watch,
        overlay,
        home,
        touch_swipe,
        performance: performance.clone(),
        memory: memory.clone(),
        extras: extras.clone(),
        intel: intel.clone(),
        state: Mutex::new(State::default()),
    });
    OverlaySuite {
        performance,
        memory,
        media,
        extras,
        intel,
        native: suite_native,
        inner,
    }
}

impl<P: OverlaySuiteParts> OverlaySuite<P> {
    pub fn start(&self) {
        let inner = &self.inner;
        inner.spawner.spawn(inner.clone().resume_left_paused());
        inner.home.start();
        inner.performance.start();
        inner.memory.start();
        inner.extras.start();
        let settings = inner.settings.get();
        inner.sync_enabled(&settings, true);
        // The listeners hold the suite weakly: the settings store and the event bus outlive it.
        let weak = Arc::downgrade(inner);
        let mut offs: Vec<Unsubscribe> = Vec::new();
        offs.push(inner.settings.on_change({
            let weak = weak.clone();
            move |next: &Settings| {
                if let Some(inner) = weak.upgrade() {
                    inner.sync_enabled(next, false);
                    inner.sync_touch_swipe(next);
                }
            }
        }));
        inner.sync_touch_swipe(&inner.settings.get());
        offs.push(inner.events.on(PlayOutEventName::SessionStarted, {
            let weak = weak.clone();
            move |_event: &PlayOutEvent| {
                if let Some(inner) = weak.upgrade() {
                    *inner.session.game_running.lock() = Some(true);
                    inner.session_changed();
                }
            }
        }));
        offs.push(inner.events.on(PlayOutEventName::SessionEnded, {
            let weak = weak.clone();
            move |_event: &PlayOutEvent| {
                if let Some(inner) = weak.upgrade() {
                    *inner.session.game_running.lock() = Some(false);
                    inner.session_changed();
                }
            }
        }));
        offs.push(inner.events.on(PlayOutEventName::StreamingSession, {
            let weak = weak.clone();
            move |event: &PlayOutEvent| {
                let (Some(inner), PlayOutEvent::StreamingSession(stream)) = (weak.upgrade(), event)
                else {
                    return;
                };
                let now = matches!(
                    stream.state,
                    StreamSessionState::Connecting | StreamSessionState::Streaming
                );
                if inner.session.streaming.swap(now, Ordering::SeqCst) == now {
                    return;
                }
                inner.session_changed();
            }
        }));
        if let Some(ingame) = &inner.ingame {
            // The pads go to the in-game overlay's page while it is shown (it has no focus to read them itself).
            offs.push(inner.pads.on_pads({
                let (ingame, events) = (Arc::downgrade(ingame), inner.events.clone());
                Arc::new(move |list: &[PadInfo]| {
                    if ingame.upgrade().is_some_and(|ingame| ingame.active()) {
                        emit_pads(&events, list.to_vec());
                    }
                })
            }));
            // A game's folder is scanned for anti-cheat when it starts, so the first Home press can already pass
            // the gate.
            offs.push(inner.events.on(PlayOutEventName::SessionStarted, {
                let ingame = Arc::downgrade(ingame);
                move |event: &PlayOutEvent| {
                    if let (Some(ingame), PlayOutEvent::SessionStarted(started)) =
                        (ingame.upgrade(), event)
                    {
                        ingame.prewarm(&started.game_id);
                    }
                }
            }));
        }
        inner.state.lock().offs.extend(offs);
    }

    pub fn home_status(&self) -> HomeButtonStatus {
        self.inner.home.status()
    }

    pub fn start_capture(&self) {
        self.inner.home.start_capture();
    }

    pub fn stop_capture(&self) {
        self.inner.home.stop_capture();
    }

    /// Outside a session the overlay does not open (the Home button brings PlayOut forward instead).
    pub async fn open(&self) {
        if self.inner.in_session() {
            self.inner.overlay.open().await;
        }
    }

    pub async fn close(&self) {
        self.inner.overlay.close(None).await;
    }

    pub fn overlay_state(&self) -> OverlayState {
        self.inner.overlay.state()
    }

    pub fn overlay_window(&self) -> Option<BrowserWindow> {
        self.inner.overlay.window()
    }

    /// The in-game overlay's offscreen window (it gets the app's events too), or `None` before its first use.
    pub fn ingame_window(&self) -> Option<BrowserWindow> {
        self.inner
            .ingame
            .as_ref()
            .and_then(|ingame| ingame.window())
    }

    pub async fn show_play_out(&self) {
        self.inner.overlay.close(no_refocus()).await;
        (self.inner.main_window.show)();
    }

    /// Close the overlay before another program's window opens (Steam's chat from the Friends tab): the game is
    /// resumed and the foreground is not handed back to it, so the program opening next can come to the front.
    pub async fn close_for_outside_window(&self) {
        self.inner.overlay.close(no_refocus()).await;
    }

    /// Run `work` with the game the overlay paused running for that moment, paused again after it while the overlay
    /// stays open (the PeerParty tab's invite: the game's own thread answers it).
    pub fn while_game_runs<T, F, Fut>(&self, work: F) -> impl Future<Output = T> + Send + 'static
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        // The overlay window's queue runs a plain future: the work and its answer go through these two.
        let pending = Arc::new(Mutex::new(Some(work)));
        let answer = Arc::new(Mutex::new(None::<T>));
        let queued = self.inner.overlay.while_running({
            let (pending, answer) = (pending.clone(), answer.clone());
            async move {
                let work = pending.lock().take();
                if let Some(work) = work {
                    let out = work().await;
                    *answer.lock() = Some(out);
                }
            }
            .boxed()
        });
        async move {
            queued.await;
            let out = answer.lock().take();
            if let Some(out) = out {
                return out;
            }
            // An overlay window that never ran it (none of PlayOut's does): the work still runs.
            let work = pending.lock().take();
            match work {
                Some(work) => work().await,
                // Started and dropped half-way: the original threw the same.
                None => panic!("the work did not finish"),
            }
        }
    }

    pub async fn quit_running_game(&self) -> bool {
        let inner = &self.inner;
        let Some(running) = inner.launcher.running() else {
            return false;
        };
        inner.overlay.close(no_refocus()).await;
        let gentler = inner
            .stop_game
            .as_ref()
            .and_then(|stop_game| stop_game(&running.game_id));
        match gentler {
            Some(stopping) => stopping.await,
            None => inner.launcher.stop(&running.game_id).await,
        }
    }

    /// Remove the power helper, putting every RivaTuner profile PlayOut changed back through it first.
    pub async fn remove_power_helper(&self) -> anyhow::Result<PerformanceStatus> {
        self.inner.extras.before_helper_removed().await;
        self.inner.performance.remove_helper().await
    }

    pub async fn display(&self) -> Option<DisplayStatus> {
        let inner = &self.inner;
        read_display(&*inner.native, Some(&*inner.overlay), &inner.log).await
    }

    pub async fn set_display_mode(
        &self,
        mode: DisplayMode,
    ) -> anyhow::Result<Option<DisplayStatus>> {
        let inner = &self.inner;
        let Some(device) = monitor_device(&*inner.native, Some(&*inner.overlay)).await else {
            return Ok(None);
        };
        let result = inner.native.set_display_mode(&device, &mode).await?;
        if !result.ok {
            return Err(anyhow::anyhow!(t_main(
                "mainOverlay.display.refused",
                Some(&translate_vars! { "code" => result.code }),
            )));
        }
        // Sync FPS + refresh follows the new rate.
        if let Err(err) = inner.extras.display_changed().await {
            inner.log.warn_with(
                "overlay: frame limit after a display change failed",
                format!("{err:#}"),
            );
        }
        Ok(self.display().await)
    }

    pub async fn media_session(&self) -> Option<MediaSession> {
        self.media.session().await
    }

    pub async fn media_control(&self, action: MediaAction) -> Option<MediaSession> {
        self.media.control(action).await
    }

    pub async fn music_library(&self) -> MusicLibrary {
        self.media.library().await
    }

    /// `for_game`: `None` not given, `Some(None)` clears the game's own profile.
    pub async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> anyhow::Result<PerformanceStatus> {
        self.inner
            .performance
            .apply(profile, for_game, options)
            .await
    }

    pub fn suspend(&self) {
        self.inner.pads.stop();
        self.inner.touch_swipe.set(false);
        self.inner.memory.suspend();
    }

    pub fn resume(&self) {
        let inner = &self.inner;
        inner.memory.resume();
        let settings = inner.settings.get();
        inner.sync_enabled(&settings, true);
        inner.sync_touch_swipe(&settings);
        let (performance, log) = (inner.performance.clone(), inner.log.clone());
        inner.spawner.spawn(async move {
            // PORT-NOTE: the original left a failure here unhandled; it is logged.
            if let Err(err) = performance.resume().await {
                log.warn_with(
                    "overlay: power profile after wake failed",
                    format!("{err:#}"),
                );
            }
        });
    }

    /// Bring a window to the foreground past Windows' foreground lock (the native host's focus helper).
    pub async fn force_foreground(&self, hwnd: &str) -> bool {
        self.inner.native.focus(hwnd).await
    }

    /// The window in front, and freezing a process (Enhanced Sleep/Wake). Its freeze and the overlay's pause share
    /// one suspend per process (pause_owners.rs).
    pub fn native(&self) -> OverlaySuiteNative {
        self.native.clone()
    }

    /// One of PlayOut's own windows (the main window, the overlay).
    pub fn is_play_out_window(&self, hwnd: &str) -> bool {
        self.inner.is_play_out_window(hwnd)
    }

    pub async fn dispose(&self) {
        let inner = &self.inner;
        let offs = std::mem::take(&mut inner.state.lock().offs);
        for off in offs {
            off();
        }
        if let Some(watch) = &inner.watch {
            watch.stop();
        }
        inner.home.dispose();
        inner.pads.stop();
        inner.touch_swipe.dispose();
        // Never leave a program paused behind PlayOut.
        // PORT-NOTE: the original caught a failing resume here ('overlay: resume on quit failed'); the overlay
        // window's release cannot fail (it logs what the native host answered itself).
        inner.overlay.release_pause().await;
        inner.overlay.dispose();
        // The DLL in a game goes dormant (DETACH): any hold ends and the controller is the game's again.
        if let Some(ingame) = &inner.ingame {
            ingame.dispose();
        }
        // The performance overlay's RivaTuner slot is released while the native host still runs.
        // A memory cleanup still running is given up on (its helper request fails when the pipe closes).
        let idle = inner.home.idle();
        let (memory, performance, extras, log) = (
            inner.memory.clone(),
            inner.performance.clone(),
            inner.extras.clone(),
            inner.log.clone(),
        );
        // A task of its own: what has not finished in time is left running, as the original's race left it.
        // PORT-NOTE: `Promise.all` gave up on the others at the first failure, so the native host could stop while the
        // performance overlay was still being released through it. Here a failure is logged and the others are still
        // waited for (within the same time).
        let settling = inner.spawner.spawn(async move {
            let ((), memory, performance, extras) = futures::join!(
                idle,
                memory.dispose(),
                performance.dispose(),
                extras.dispose()
            );
            for err in [memory.err(), performance.err(), extras.err()]
                .into_iter()
                .flatten()
            {
                log.warn_with("overlay suite dispose", format!("{err:#}"));
            }
        });
        if let Some(settling) = settling {
            let _ = tokio::time::timeout(Duration::from_millis(DISPOSE_WAIT_MS), settling).await;
        }
        inner.native.dispose();
        inner.intel.dispose();
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The real parts
// ---------------------------------------------------------------------------------------------------------------
//
// Everything above uses the suite's own traits and wiring structs; only this section names the real services.

use crate::overlay::ingame::gate::IngameRunning;
use crate::overlay::ingame::service::{create_ingame_overlay, IngameOverlayDeps};
use crate::overlay::ingame::session::IngameGame;
use crate::performance::memory::service::{
    create_memory_service, MemoryService, MemoryServiceDeps,
};
use crate::performance::service::{
    create_performance_service, PerformanceService, PerformanceServiceDeps,
};
use crate::rtss::service::{create_rtss_service, RtssService, RtssServiceDeps};
use crate::services::library_service::LibraryService;
use crate::system::SystemService;
use crate::touch_swipe::watcher::{create_touch_swipe_watcher, TouchSwipeDeps, TouchSwipeWatcher};

impl OverlaySuiteLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn get_game_view(&self, id: &str) -> Option<Game> {
        LibraryService::get_game_view(self, id)
    }

    fn view_games(&self) -> Option<Vec<Game>> {
        Some(LibraryService::view_games(self))
    }

    fn games(&self) -> Option<Vec<Game>> {
        Some(LibraryService::games(self))
    }

    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<()> {
        let updated: anyhow::Result<Game> =
            LibraryService::update_game(self, id, patch, None).settle();
        updated.map(|_| ())
    }
}

#[async_trait]
impl OverlayExtrasSystem for SystemService {
    async fn perf(&self) -> anyhow::Result<PerfSample> {
        SystemService::perf(self).await.settle()
    }

    async fn status(&self) -> anyhow::Result<SystemStatus> {
        SystemService::status(self).await.settle()
    }
}

impl SuiteTouchSwipe for TouchSwipeWatcher {
    fn set(&self, wanted: bool) {
        TouchSwipeWatcher::set(self, wanted);
    }

    fn dispose(&self) {
        TouchSwipeWatcher::dispose(self);
    }
}

#[async_trait]
impl SuitePerformance for PerformanceService {
    fn start(&self) {
        PerformanceService::start(self);
    }

    async fn apply(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> anyhow::Result<PerformanceStatus> {
        PerformanceService::apply(self, profile, for_game, options)
            .await
            .settle()
    }

    async fn remove_helper(&self) -> anyhow::Result<PerformanceStatus> {
        PerformanceService::remove_helper(self).await.settle()
    }

    async fn resume(&self) -> anyhow::Result<()> {
        PerformanceService::resume(self).await.settle()
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        PerformanceService::dispose(self).await.settle()
    }
}

/// The performance service as the extras take it.
struct PerformanceForExtras(Arc<PerformanceService>);

#[async_trait]
impl OverlayExtrasPerformance for PerformanceForExtras {
    fn status(&self) -> PerformanceStatus {
        self.0.status()
    }

    async fn rtss_helper(&self) -> anyhow::Result<bool> {
        Ok(self.0.rtss_helper().await.is_some())
    }

    async fn refresh(&self) -> anyhow::Result<PerformanceStatus> {
        self.0.refresh().await.settle()
    }
}

#[async_trait]
impl SuiteMemory for MemoryService {
    fn start(&self) {
        MemoryService::start(self);
    }

    fn suspend(&self) {
        MemoryService::suspend(self);
    }

    fn resume(&self) {
        MemoryService::resume(self);
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        MemoryService::dispose(self).await.settle()
    }
}

/// The RTSS service as the extras take it (the interface's methods, one to one).
struct RtssForExtras(RtssService);

#[async_trait]
impl OverlayExtrasRtss for RtssForExtras {
    async fn status(
        &self,
        fresh: bool,
    ) -> anyhow::Result<playout_shared::overlay_extras::RtssStatus> {
        self.0.status(fresh).await.settle()
    }

    async fn game_fps(
        &self,
        pids: &[u32],
    ) -> anyhow::Result<Option<crate::rtss::service::GameFps>> {
        self.0.game_fps(pids).await.settle()
    }

    async fn hooked_exe(&self, pids: &[u32]) -> anyhow::Result<Option<String>> {
        self.0.hooked_exe(pids).await.settle()
    }

    async fn set_frame_limit(&self, exe: &str, fps: i64) -> anyhow::Result<()> {
        self.0.set_frame_limit(exe, fps).await.settle()
    }

    async fn exclude_self(&self, exe: &str) -> anyhow::Result<()> {
        self.0.exclude_self(exe).await.settle()
    }

    async fn restore_all(&self) -> anyhow::Result<i64> {
        self.0.restore_all().await.settle()
    }

    async fn osd_write(&self, text: &str) -> anyhow::Result<bool> {
        self.0.osd_write(text).await.settle()
    }

    async fn osd_release(&self) -> anyhow::Result<bool> {
        self.0.osd_release().await.settle()
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        self.0.dispose().await.settle()
    }
}

/// The app's parts: the real modules.
pub struct RealOverlaySuiteParts;

impl OverlaySuiteParts for RealOverlaySuiteParts {
    type Performance = PerformanceService;
    type Memory = MemoryService;
    type Extras = OverlayExtras;

    fn native(&self, deps: NativeOpsDeps) -> Arc<dyn NativeOps> {
        Arc::new(create_native_ops(deps))
    }

    fn pads(&self, deps: PadReaderDeps) -> Arc<dyn SuitePads> {
        Arc::new(create_pad_reader(deps))
    }

    fn ingame(&self, wiring: IngameWiring) -> Arc<dyn SuiteIngame> {
        let (running, notify) = (wiring.running, wiring.notify);
        // `impl SuiteIngame for IngameOverlay` is in ingame/service.rs.
        Arc::new(create_ingame_overlay(IngameOverlayDeps {
            log: wiring.log,
            settings: wiring.settings,
            running: Arc::new(move || {
                running().map(|running| IngameRunning {
                    game_id: running.game_id,
                    launch_option_id: running.launch_option_id,
                    launched_exe: running.launched_exe,
                })
            }),
            game: wiring.game,
            games: wiring.games,
            running_images: wiring.running_images,
            helper_dir: wiring.helper_dir,
            load: wiring.load,
            scale_factor: wiring.scale_factor,
            pads: wiring.pads,
            notify: Arc::new(move |game: &IngameGame, message: &str| {
                notify(&game.id, &game.title, message)
            }),
        }))
    }

    fn overlay_window(&self, deps: OverlayWindowDeps) -> Arc<dyn SuiteOverlayWindow> {
        Arc::new(create_overlay_window(deps))
    }

    fn home(&self, deps: HomeButtonServiceDeps) -> Arc<dyn SuiteHome> {
        Arc::new(create_home_button_service(deps))
    }

    fn touch_swipe(&self, wiring: TouchSwipeWiring) -> Arc<dyn SuiteTouchSwipe> {
        Arc::new(create_touch_swipe_watcher(TouchSwipeDeps {
            log: wiring.log,
            on_swipe: wiring.on_swipe,
            spawn: None,
        }))
    }

    fn performance(&self, wiring: PerformanceWiring) -> Arc<PerformanceService> {
        Arc::new(create_performance_service(PerformanceServiceDeps {
            settings: wiring.settings,
            library: wiring.library,
            launcher: wiring.launcher,
            events: wiring.events,
            log: wiring.log,
            data_dir: wiring.data_dir,
            set_power_mode: Some(wiring.set_power_mode),
            io: None,
        }))
    }

    fn memory(&self, wiring: MemoryWiring<Self>) -> Arc<MemoryService> {
        let (in_session, performance) = (wiring.in_session, wiring.performance.clone());
        let tier = wiring.performance;
        Arc::new(create_memory_service(MemoryServiceDeps {
            settings: wiring.settings,
            events: wiring.events,
            log: wiring.log,
            launcher: wiring.launcher,
            library: wiring.library,
            native: wiring.native,
            // The power helper frees memory system-wide only during a session; outside one PlayOut's own trim runs
            // alone.
            helper: Arc::new(move || {
                let (in_session, performance) = (in_session.clone(), performance.clone());
                async move {
                    if in_session() {
                        performance.memory_helper().await
                    } else {
                        None
                    }
                }
                .boxed()
            }),
            system_tier: Arc::new(move || tier.memory_tier()),
            own_names: Some(wiring.own_names),
            io: None,
        }))
    }

    fn rtss(&self, wiring: RtssWiring<Self>) -> Arc<dyn OverlayExtrasRtss> {
        let performance = wiring.performance;
        Arc::new(RtssForExtras(create_rtss_service(RtssServiceDeps {
            native: wiring.native,
            helper: Arc::new(move || {
                let performance = performance.clone();
                async move { performance.rtss_helper().await }.boxed()
            }),
            log: wiring.log,
            read_install: None,
            now: None,
            sleep: None,
        })))
    }

    fn extras_performance(
        &self,
        performance: &Arc<PerformanceService>,
    ) -> Arc<dyn OverlayExtrasPerformance> {
        Arc::new(PerformanceForExtras(performance.clone()))
    }

    fn extras(&self, deps: OverlayExtrasDeps) -> Arc<OverlayExtras> {
        Arc::new(create_overlay_extras(deps))
    }
}
