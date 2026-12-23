//! The overlay window (docs/home-overlay.md, "Overlay window behaviour"): a second, transparent, always-on-top
//! window that loads the same app page with ?overlay=1. It is created hidden so the home button opens it without
//! delay, covers the foreground game's monitor and takes the foreground; on close the game gets it back.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay::OverlayState;
use playout_shared::types::PlayOutEvent;
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::ingame::session::TryOpenOptions;
use super::overlay_logic::{
    anti_cheat_running, opened_state, overlay_bounds, overlay_target, pausable, resume_settled,
    same_state, ForegroundWindow, OverlayDisplay, OverlayScreen, OverlayTarget, Rect, CLOSED_STATE,
};
use super::pause_owners::OpChain;
use crate::events::EventBus;
use crate::host::{
    host, AlwaysOnTopLevel, BrowserWindow, Host, HostEvent, NavigationGuard, NavigationRequest,
    Unsubscribe, WebPreferences, WindowEvent, WindowOpenDecision, WindowOpenHandler, WindowOptions,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{NativeOps, PauseResult};
use crate::util::app_origin::is_app_url;

/// The native host calls the overlay uses (src/main/native-host/native-ops.ts): `Pick<NativeOps, 'foreground' |
/// 'focus' | 'restore' | 'pauseProcess'>`. Every [`NativeOps`] is one; the lead passes the real one.
///
/// PORT-NOTE: none of these calls can fail (the native host's own never do: they answer `None` / `false`), so the
/// original's `.catch()` around each of them has no counterpart.
#[async_trait]
pub trait OverlayNative: Send + Sync {
    async fn foreground(&self) -> Option<ForegroundWindow>;
    /// Bring a window to the foreground; true when it is the foreground afterwards.
    async fn focus(&self, hwnd: &str) -> bool;
    /// Give a saved window (the game) the foreground back, restoring it if minimized.
    async fn restore(&self, hwnd: &str);
    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult;
    /// A window's native handle in the same string form as `foreground().hwnd` (native-ops' hwndOf).
    ///
    /// PORT-NOTE: the host's `native_handle()` already is that decimal string (Electron handed out a buffer), so
    /// this is the handle itself unless a test says otherwise.
    fn hwnd_of(&self, handle: &str) -> anyhow::Result<String> {
        Ok(handle.to_string())
    }
}

#[async_trait]
impl<T: NativeOps + ?Sized> OverlayNative for T {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        NativeOps::foreground(self).await
    }

    async fn focus(&self, hwnd: &str) -> bool {
        NativeOps::focus(self, hwnd).await
    }

    async fn restore(&self, hwnd: &str) {
        NativeOps::restore(self, hwnd).await
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        NativeOps::pause_process(self, pid, pause, created).await
    }
}

/// The part of a window the overlay drives (a fake in tests). Every [`BrowserWindow`] is one.
pub trait OverlayWin: Send + Sync {
    fn is_destroyed(&self) -> bool;
    fn is_visible(&self) -> bool;
    fn show(&self);
    fn hide(&self);
    fn focus(&self);
    fn destroy(&self);
    fn set_bounds(&self, bounds: Rect);
    fn get_bounds(&self) -> Rect;
    fn set_always_on_top(&self, flag: bool, level: Option<AlwaysOnTopLevel>);
    /// Show without activating (the game keeps the foreground).
    fn show_inactive(&self);
    /// False: clicks never activate the window (WS_EX_NOACTIVATE).
    fn set_focusable(&self, focusable: bool);
    fn set_skip_taskbar(&self, skip: bool);
    /// The native handle as the host reports it; `None` when it has none.
    fn get_native_window_handle(&self) -> Option<String>;
    /// `on('closed', listener)`.
    fn on_closed(&self, listener: Box<dyn Fn() + Send + Sync>);
    /// `webContents.setWindowOpenHandler(handler)`.
    fn set_window_open_handler(&self, handler: WindowOpenHandler);
    /// `webContents.on('will-navigate' | 'will-redirect', ...)`: the guard answers true to stop the navigation.
    fn on_navigation(&self, guard: NavigationGuard);
    /// The host's window behind this one (`None` for a fake).
    fn browser_window(&self) -> Option<BrowserWindow> {
        None
    }
}

impl OverlayWin for BrowserWindow {
    fn is_destroyed(&self) -> bool {
        BrowserWindow::is_destroyed(self)
    }

    fn is_visible(&self) -> bool {
        BrowserWindow::is_visible(self)
    }

    fn show(&self) {
        BrowserWindow::show(self);
    }

    fn hide(&self) {
        BrowserWindow::hide(self);
    }

    fn focus(&self) {
        BrowserWindow::focus(self);
    }

    fn destroy(&self) {
        BrowserWindow::destroy(self);
    }

    fn set_bounds(&self, bounds: Rect) {
        BrowserWindow::set_bounds(self, bounds.into());
    }

    fn get_bounds(&self) -> Rect {
        BrowserWindow::bounds(self).into()
    }

    fn set_always_on_top(&self, flag: bool, level: Option<AlwaysOnTopLevel>) {
        BrowserWindow::set_always_on_top(self, flag, level);
    }

    fn show_inactive(&self) {
        BrowserWindow::show_inactive(self);
    }

    fn set_focusable(&self, focusable: bool) {
        BrowserWindow::set_focusable(self, focusable);
    }

    fn set_skip_taskbar(&self, skip: bool) {
        BrowserWindow::set_skip_taskbar(self, skip);
    }

    fn get_native_window_handle(&self) -> Option<String> {
        BrowserWindow::native_handle(self)
    }

    fn on_closed(&self, listener: Box<dyn Fn() + Send + Sync>) {
        // Never unsubscribed: the host forgets a window's listeners when the window is gone.
        let _ = BrowserWindow::on(self, move |event| {
            if matches!(event, WindowEvent::Closed) {
                listener();
            }
        });
    }

    fn set_window_open_handler(&self, handler: WindowOpenHandler) {
        BrowserWindow::set_window_open_handler(self, move |url| handler(url));
    }

    fn on_navigation(&self, guard: NavigationGuard) {
        let _ = BrowserWindow::on_navigation(self, move |request| guard(request));
    }

    fn browser_window(&self) -> Option<BrowserWindow> {
        Some(self.clone())
    }
}

/// The host's screen as the overlay window uses it: the bounds lookups, and the display change events that re-fit an
/// open overlay (a resolution change, a monitor unplugged). The events are optional so a bare fake still works.
pub trait OverlayWindowScreen: OverlayScreen {
    /// `on('display-metrics-changed' | 'display-removed', listener)`; what it returns is `removeListener` for both.
    /// `None`: this screen reports no display events.
    fn on_display_change(&self, _listener: Arc<dyn Fn() + Send + Sync>) -> Option<Unsubscribe> {
        None
    }
}

/// The real screen: the host's (Electron's `screen`).
pub struct HostScreen(pub Arc<dyn Host>);

impl OverlayScreen for HostScreen {
    fn get_display_matching(&self, rect: Rect) -> anyhow::Result<OverlayDisplay> {
        Ok(OverlayDisplay {
            bounds: self.0.display_matching(rect.into()).bounds.into(),
        })
    }

    fn get_primary_display(&self) -> OverlayDisplay {
        OverlayDisplay {
            bounds: self.0.primary_display().bounds.into(),
        }
    }

    fn screen_to_dip_rect(&self, rect: Rect) -> Option<anyhow::Result<Rect>> {
        // Electron has the call on Windows only.
        cfg!(windows).then(|| Ok(self.0.screen_to_dip_rect(rect.into()).into()))
    }
}

impl OverlayWindowScreen for HostScreen {
    fn on_display_change(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Option<Unsubscribe> {
        Some(self.0.state().subscribe(Arc::new(move |event: &HostEvent| {
            if matches!(
                event,
                HostEvent::DisplayMetricsChanged | HostEvent::DisplayRemoved
            ) {
                listener();
            }
        })))
    }
}

/// How long after an open over an exclusive full-screen game the bounds are read again, when the game minimized
/// anyway (see EXCLUSIVE_PAUSE_DELAY_MS): Windows then switches the monitor back to the desktop mode.
pub const EXCLUSIVE_REFIT_MS: u64 = 600;

/// The overlay opens over an exclusive full-screen game without taking the foreground (shown inactive), so a game
/// that Windows composes (fullscreen optimizations) keeps it and does not minimize. A game in true exclusive mode
/// (Spelunky 2 set to Fullscreen: any window over it, active or not, makes it drop out) still loses the foreground
/// and minimizes: this long after opening, the overlay looks whether the game still has it. If not, the overlay takes
/// the foreground (so it can be used) and the game is paused only then, or it would stay frozen over the screen; it
/// is restored on close.
pub const EXCLUSIVE_PAUSE_DELAY_MS: u64 = 500;
/// How long opening waits for the list of running programs (the anti-cheat check) before giving up on the pause. Open
/// and close run one at a time, so a list that hangs must not keep the overlay from being closed.
pub const PAUSE_CHECK_MS: u64 = 2000;
/// A resume the native host did not answer is retried this often, this many times.
const RESUME_RETRY_MS: u64 = 3000;
const RESUME_RETRIES: u32 = 10;

/// A paused program, kept on disk so a crash or a forced quit never leaves it frozen (resumed at the next start).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PausedRecord {
    pub pid: i64,
    /// Its start time (ms since 1601), so a PID reused since is never resumed by mistake.
    pub created: i64,
    pub program: String,
}

/// The in-game overlay (ingame/session.rs): over a game in true exclusive full screen the overlay is drawn inside the
/// game instead of as a window, which would make the game minimize.
#[async_trait]
pub trait OverlayIngame: Send + Sync {
    /// True when the overlay is now shown inside the game; false: the window overlay opens as before.
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> anyhow::Result<bool>;
    async fn close(&self) -> anyhow::Result<()>;
    fn active(&self) -> bool;
}

/// `events.emit('overlay:state', payload)`.
pub trait OverlayWindowEvents: Send + Sync {
    fn emit(&self, state: &OverlayState);
}

impl OverlayWindowEvents for EventBus {
    fn emit(&self, state: &OverlayState) {
        EventBus::emit(self, PlayOutEvent::OverlayState(state.clone()));
    }
}

/// Where the paused program is recorded (`None`: none paused).
#[async_trait]
pub trait PausedStore: Send + Sync {
    async fn save(&self, record: Option<PausedRecord>) -> anyhow::Result<()>;
}

/// The program under the overlay, as the competitive check gets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PauseBlockedTarget {
    pub program: String,
    /// The full path of the program, when known.
    pub exe: Option<String>,
}

/// `(ms) => Promise<void>`.
pub type SleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;
/// `() => Promise<Set<string> | null>`.
pub type RunningImagesFn =
    Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<String>>> + Send + Sync>;

pub struct OverlayWindowDeps {
    pub log: Logger,
    // NOT-PORTED: `preload` (the path of Electron's preload script): there is no preload bridge, the overlay's page
    // is PlayOut's own UI and reaches the API directly.
    /// Load the app page with ?overlay=1 into the window (the same page as the main window: is_app_url ignores the
    /// query).
    pub load:
        Arc<dyn Fn(Arc<dyn OverlayWin>) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
    pub native: Arc<dyn OverlayNative>,
    /// The host's screen (injectable for tests): [`HostScreen`].
    pub screen: Arc<dyn OverlayWindowScreen>,
    pub events: Arc<dyn OverlayWindowEvents>,
    /// Pause the program the overlay opens over (Settings › Controls).
    pub pause_game: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Lower-case image names of the running processes, or `None` when unknown. A program is paused only when they
    /// are known and no anti-cheat service is among them (as Enhanced Sleep/Wake: a suspended game could be flagged).
    pub running_images: RunningImagesFn,
    /// Why the program under the overlay must not be paused even without an anti-cheat service running (a
    /// competitive online game: Filters > Online Multiplayer > All Competitive), or `None`.
    pub pause_blocked_by:
        Option<Arc<dyn Fn(&PauseBlockedTarget) -> anyhow::Result<Option<String>> + Send + Sync>>,
    /// Where the paused program is recorded.
    pub paused_store: Option<Arc<dyn PausedStore>>,
    /// Tests.
    pub sleep: Option<SleepFn>,
    /// This process's PID (tests).
    pub own_pid: Option<i64>,
    /// The PlayOut game running now, if any (its id).
    pub running: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    /// Is this handle one of PlayOut's own windows (main or overlay)?
    pub is_play_out_window: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// Window factory (tests pass a fake). Defaults to `BrowserWindow::create` on the host.
    pub create_window:
        Option<Arc<dyn Fn(WindowOptions) -> anyhow::Result<Arc<dyn OverlayWin>> + Send + Sync>>,
    /// The in-game overlay, tried first over an exclusive full-screen game.
    pub ingame: Option<Arc<dyn OverlayIngame>>,
    /// Tests: which address is the app's own page. Defaults to [`is_app_url`] (the TS test mocked that module).
    pub is_app_url: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CloseOptions {
    /// Give the foreground back to the window the overlay opened over (default true). "PlayOut" and "Quit game" pass
    /// false: the main window is brought up instead, or the game is gone.
    pub refocus: Option<bool>,
}

/// PORT-NOTE: the TS took Electron's `preload` path and set `sandbox`, `contextIsolation` and `nodeIntegration`;
/// none of them exists here (see [`WebPreferences`]).
pub fn overlay_window_options() -> WindowOptions {
    WindowOptions {
        label: "overlay".to_string(),
        show: false,
        frame: false,
        transparent: true,
        background_color: Some("#00000000".to_string()),
        resizable: false,
        movable: false,
        minimizable: false,
        maximizable: false,
        fullscreenable: false,
        skip_taskbar: true,
        focusable: true,
        has_shadow: false,
        auto_hide_menu_bar: true,
        title: "PlayOut overlay".to_string(),
        web_preferences: WebPreferences {
            spellcheck: false,
            // The music player lives in this page and must keep playing while the overlay is hidden.
            background_throttling: false,
            ..WebPreferences::default()
        },
        ..WindowOptions::default()
    }
}

type Loaded = Shared<BoxFuture<'static, ()>>;

struct State {
    win: Option<Arc<dyn OverlayWin>>,
    loaded: Loaded,
    current: OverlayState,
    target: Option<OverlayTarget>,
    /// The overlay took the foreground on this open (no game under it, or a game that lost it anyway).
    took_foreground: bool,
    last_monitor: Option<String>,
    /// This open is drawn inside the game (the window stays hidden).
    ingame_open: bool,
    /// The program paused while the overlay is open (resumed on close, or at the next start after a crash).
    paused: Option<PausedRecord>,
    disposed: bool,
    refit_timer: Option<JoinHandle<()>>,
    /// Which re-fit timer is the pending one (a timer that was replaced or cleared does nothing).
    refit_gen: u64,
    /// A resume the host did not answer is tried again in the background until it settles (or the next open).
    retry_timer: Option<JoinHandle<()>>,
    retry_gen: u64,
    retries: u32,
    display_events: Option<Unsubscribe>,
}

struct Inner {
    deps: OverlayWindowDeps,
    st: Mutex<State>,
    // Open and close run one at a time: a double press of the home button (or a press while the renderer asks to
    // close) must not interleave two focus dances.
    chain: OpChain,
}

/// PORT-NOTE: `open`, `close`, `toggle`, `release_pause`, `adopt_paused` and `while_running` take their place in the
/// queue when they are called (as the TS promises did), but run only when what they return is awaited or spawned.
#[derive(Clone)]
pub struct OverlayWindow {
    inner: Arc<Inner>,
}

/// Run in the background (`void promise`). Outside a runtime there is nothing to run it on.
fn detach(future: impl Future<Output = ()> + Send + 'static) {
    if let Ok(handle) = Handle::try_current() {
        let log = crate::logger::create_logger("overlay");
        handle.spawn(crate::main_process::log_panic(log, future));
    }
}

/// `/^https?:/i`
fn is_http_url(url: &str) -> bool {
    let bytes = url.as_bytes();
    let starts = |prefix: &[u8]| {
        bytes
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    };
    starts(b"http:") || starts(b"https:")
}

fn thin<T: ?Sized>(pointer: *const T) -> *const () {
    pointer.cast()
}

impl Inner {
    fn alive(&self) -> Option<Arc<dyn OverlayWin>> {
        let win = self.st.lock().win.clone()?;
        (!win.is_destroyed()).then_some(win)
    }

    fn sleep(&self, ms: u64) -> BoxFuture<'static, ()> {
        match &self.deps.sleep {
            Some(sleep) => sleep(ms),
            None => tokio::time::sleep(Duration::from_millis(ms)).boxed(),
        }
    }

    fn own_pid(&self) -> i64 {
        self.deps
            .own_pid
            .unwrap_or_else(|| i64::from(std::process::id()))
    }

    fn pause_game(&self) -> bool {
        self.deps.pause_game.as_ref().is_some_and(|f| f())
    }

    fn serialize<F>(&self, op: F) -> impl Future<Output = ()> + Send + 'static
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.chain.run(op)
    }

    /// While the overlay is open, cover the whole of the display it is on now. The display's mode may have changed
    /// under it (an exclusive game's mode going away when the game minimizes, a resolution change, a monitor
    /// unplugged: get_display_matching then picks the nearest remaining display).
    fn refit(&self) {
        let Some(w) = self.alive() else {
            return;
        };
        {
            let st = self.st.lock();
            if st.disposed || !st.current.open {
                return;
            }
        }
        if !w.is_visible() {
            return;
        }
        let now = w.get_bounds();
        match self.deps.screen.get_display_matching(now) {
            Ok(display) => {
                let bounds = display.bounds;
                if bounds == now {
                    return;
                }
                w.set_bounds(bounds);
                self.deps.log.info(format!(
                    "overlay re-fitted to {}x{} at {},{}",
                    bounds.width, bounds.height, bounds.x, bounds.y
                ));
            }
            Err(err) => self.deps.log.warn_with("overlay: re-fit failed", err),
        }
    }

    fn clear_refit(&self) {
        let mut st = self.st.lock();
        st.refit_gen += 1;
        if let Some(timer) = st.refit_timer.take() {
            timer.abort();
        }
    }

    fn set_state(&self, next: OverlayState) {
        {
            let mut st = self.st.lock();
            if same_state(&st.current, &next) {
                return;
            }
            st.current = next.clone();
        }
        self.deps.events.emit(&next);
    }

    fn own_hwnd(&self) -> Option<String> {
        let w = self.alive()?;
        let handle = w.get_native_window_handle()?;
        self.deps.native.hwnd_of(&handle).ok()
    }

    fn create(self: &Arc<Self>) {
        if self.st.lock().disposed || self.alive().is_some() {
            return;
        }
        let log = &self.deps.log;
        let options = overlay_window_options();
        let made = match &self.deps.create_window {
            Some(make) => make(options),
            None => {
                BrowserWindow::create(&host(), options).map(|w| Arc::new(w) as Arc<dyn OverlayWin>)
            }
        };
        let w = match made {
            Ok(w) => w,
            Err(err) => {
                // PORT-NOTE: `new BrowserWindow` threw out of create(); here the overlay stays without a window
                // and the next open tries again.
                log.error_with("overlay: the window could not be created", err);
                return;
            }
        };
        self.st.lock().win = Some(w.clone());
        {
            let inner = Arc::downgrade(self);
            let window = Arc::downgrade(&w);
            w.on_closed(Box::new(move || {
                if let Some(inner) = inner.upgrade() {
                    inner.on_window_closed(&window);
                }
            }));
        }
        w.set_window_open_handler(Arc::new(|url: &str| {
            if is_http_url(url) {
                let url = url.to_string();
                detach(async move {
                    let _ = host().open_external(&url).await;
                });
            }
            WindowOpenDecision::Deny
        }));
        // Same guard as the main window: this document may only ever be the app entry.
        {
            let log = log.clone();
            let is_app = self.deps.is_app_url.clone();
            w.on_navigation(Arc::new(move |request: &NavigationRequest| {
                let ours = match &is_app {
                    Some(is_app) => is_app(&request.url),
                    None => is_app_url(Some(&request.url), None),
                };
                if ours {
                    return false;
                }
                log.warn(format!("overlay: blocked navigation to {}", request.url));
                true
            }));
        }
        let loaded: Loaded = {
            let log = log.clone();
            let load = (self.deps.load)(w);
            async move {
                if let Err(err) = crate::main_process::caught(load).await {
                    log.error_with("overlay: load failed", err);
                }
            }
            .boxed()
            .shared()
        };
        self.st.lock().loaded = loaded.clone();
        // The load starts now (the home button then opens the overlay without delay), not at the first open.
        detach(loaded);
        log.info("overlay window created");
    }

    /// Closed from outside (Alt+F4 while it had focus): the next open creates a new one.
    fn on_window_closed(self: &Arc<Self>, window: &Weak<dyn OverlayWin>) {
        {
            let mut st = self.st.lock();
            if st
                .win
                .as_ref()
                .is_some_and(|w| thin(Arc::as_ptr(w)) == thin(window.as_ptr()))
            {
                st.win = None;
            }
            st.target = None;
        }
        self.clear_refit();
        self.set_state(CLOSED_STATE);
        // The game paused under it runs again (queued after an open still in progress, which may have paused it).
        let inner = self.clone();
        detach(self.serialize(async move {
            inner.resume_paused().await;
            inner.retry_unless_open();
        }));
    }

    /// `if (paused && !current.open) scheduleResumeRetry()`.
    fn retry_unless_open(self: &Arc<Self>) {
        let wanted = {
            let st = self.st.lock();
            st.paused.is_some() && !st.current.open
        };
        if wanted {
            self.schedule_resume_retry();
        }
    }

    async fn do_open(self: &Arc<Self>) {
        let (disposed, open, ingame_open) = {
            let st = self.st.lock();
            (st.disposed, st.current.open, st.ingame_open)
        };
        if disposed || (open && (ingame_open || self.alive().is_some_and(|w| w.is_visible()))) {
            return;
        }
        self.create();
        let loaded = self.st.lock().loaded.clone();
        loaded.await;
        let Some(w) = self.alive() else {
            return;
        };
        let log = &self.deps.log;
        let native = &self.deps.native;

        let fg = native.foreground().await;
        let own = self.own_hwnd();
        let target = overlay_target(fg.as_ref(), own.as_deref(), |hwnd| {
            (self.deps.is_play_out_window)(hwnd)
        });
        {
            let mut st = self.st.lock();
            if let Some(device) = fg
                .as_ref()
                .and_then(|f| f.monitor.as_ref())
                .map(|m| m.device.as_str())
                .filter(|device| !device.is_empty())
            {
                st.last_monitor = Some(device.to_string());
            }
            st.target = target.clone();
        }
        let own_pid = self.own_pid();
        let exe = fg
            .as_ref()
            .map(|f| f.exe.clone())
            .filter(|exe| !exe.is_empty());

        // Over a game in true exclusive full screen the overlay is drawn inside the game when it may be
        // (ingame/gate.rs): no window is shown, the game keeps the foreground and is never suspended ("Pause the
        // game" holds it on its last frame instead). Anything else, or any failure, opens the window overlay below.
        if let (Some(t), Some(fg), Some(ingame)) = (
            target.as_ref().filter(|t| t.exclusive),
            fg.as_ref(),
            self.deps.ingame.as_ref(),
        ) {
            let hold = self.pause_game()
                && pausable(Some(t), own_pid)
                && self.pause_allowed(t, exe.clone()).await;
            let inside = match ingame.try_open(t, fg, TryOpenOptions { hold }).await {
                Ok(inside) => inside,
                Err(err) => {
                    log.warn_with("overlay: in-game overlay failed", err);
                    false
                }
            };
            if inside {
                {
                    let mut st = self.st.lock();
                    st.ingame_open = true;
                    st.took_foreground = false;
                }
                log.info(format!(
                    "overlay opened inside {} ({}{})",
                    t.program,
                    t.hwnd,
                    if hold { ", held" } else { "" }
                ));
                let running = (self.deps.running)();
                self.set_state(OverlayState {
                    ingame: Some(true),
                    paused: hold.then_some(true),
                    ..opened_state(Some(t), running.as_deref())
                });
                return;
            }
        }

        // The target as it is now: a window closed from outside during the in-game attempt has none.
        let target = self.st.lock().target.clone();
        let bounds = overlay_bounds(&*self.deps.screen, fg.as_ref());
        // The anti-cheat check starts now, so the list of running programs is read while the overlay takes the
        // foreground.
        let may_pause: Option<BoxFuture<'static, bool>> = match target.as_ref() {
            Some(t) if self.pause_game() && pausable(Some(t), own_pid) => {
                let check = self.pause_allowed(t, exe.clone());
                Some(match Handle::try_current() {
                    Ok(handle) => handle
                        .spawn(check)
                        .map(|done| done.unwrap_or(false))
                        .boxed(),
                    Err(_) => check,
                })
            }
            _ => None,
        };

        // Over an exclusive full-screen game the overlay never takes the foreground: the game would minimize. The
        // overlay is driven by the controller, which reaches it without focus (main reads the Home button, the
        // renderer the pad). Over anything else (a windowed or borderless game, the desktop, Steam, PlayOut) it takes
        // the foreground as always: the program under it then stops reading the pad and the keyboard reaches the
        // overlay.
        let inactive = target.as_ref().is_some_and(|t| t.exclusive);
        self.st.lock().took_foreground = false;
        if w.is_destroyed() {
            // Closed from outside while the open waited: Electron threw on the first call to the dead window, which
            // ended the open there (nothing is shown, so the state stays closed).
            log.error("overlay operation failed: the window was closed while it opened");
            return;
        }
        Self::set_focusable(&*w, !inactive);
        w.set_bounds(bounds);
        // Windows can drop the topmost flag while hidden, so it is set on every open.
        w.set_always_on_top(true, Some(AlwaysOnTopLevel::ScreenSaver));
        if inactive {
            w.show_inactive();
        } else {
            w.show();
        }
        // A move across monitors with different scaling can resize the window on show; set the bounds again.
        w.set_bounds(bounds);
        if !inactive {
            self.take_foreground(own).await;
        }

        // Read again: the window may have been closed from outside while it took the foreground.
        let target = self.st.lock().target.clone();
        log.info(format!(
            "overlay opened over {}",
            match &target {
                Some(t) => format!(
                    "{} ({}{})",
                    t.program,
                    t.hwnd,
                    if t.exclusive { ", exclusive" } else { "" }
                ),
                None => "PlayOut/nothing".to_string(),
            }
        ));
        let running = (self.deps.running)();
        self.set_state(opened_state(target.as_ref(), running.as_deref()));

        // A game in true exclusive mode may have minimized anyway: then the overlay takes the foreground (see
        // EXCLUSIVE_PAUSE_DELAY_MS). The anti-cheat check for the pause goes on meanwhile.
        if let Some(t) = target.as_ref().filter(|t| t.exclusive) {
            self.sleep(EXCLUSIVE_PAUSE_DELAY_MS).await;
            let front = native.foreground().await;
            let still = {
                let st = self.st.lock();
                st.current.open && st.target.as_ref() == Some(t)
            };
            if still && self.alive().is_some() && front.is_some_and(|front| front.hwnd != t.hwnd) {
                log.info(format!(
                    "overlay: {} lost the foreground anyway; the overlay takes it",
                    t.program
                ));
                if let Some(now) = self.alive() {
                    Self::set_focusable(&*now, true);
                }
                self.take_foreground(self.own_hwnd()).await;
            }
        }

        // Pause the program under the overlay, so it takes no input (the controller reaches every program).
        // A program still paused (an earlier resume failed) runs again first, so no process is ever suspended twice.
        self.resume_paused().await;
        // The target as it is now: a window closed from outside meanwhile has none.
        let (now_target, has_paused) = {
            let st = self.st.lock();
            (st.target.clone(), st.paused.is_some())
        };
        if let (Some(may_pause), Some(t), false) = (may_pause, now_target, has_paused) {
            let allowed = may_pause.await;
            if allowed && self.st.lock().current.open && self.alive().is_some() {
                let result = native.pause_process(t.pid, true, None).await;
                match result.created.filter(|created| result.ok && *created != 0) {
                    Some(created) => {
                        let record = PausedRecord {
                            pid: t.pid,
                            created,
                            program: t.program.clone(),
                        };
                        self.st.lock().paused = Some(record.clone());
                        self.save_paused(Some(record), "overlay: pause record not saved")
                            .await;
                        let current = self.st.lock().current.clone();
                        self.set_state(OverlayState {
                            paused: Some(true),
                            ..current
                        });
                        log.info(format!("overlay: paused {} ({})", t.program, t.pid));
                    }
                    None => log.info(format!(
                        "overlay: {} could not be paused ({})",
                        t.program,
                        result.error.as_deref().unwrap_or("unknown")
                    )),
                }
            }
        }

        self.clear_refit();
        let refit_wanted = {
            let st = self.st.lock();
            st.target.as_ref().is_some_and(|t| t.exclusive) && st.took_foreground
        };
        if refit_wanted {
            if let Ok(handle) = Handle::try_current() {
                let mut st = self.st.lock();
                st.refit_gen += 1;
                let generation = st.refit_gen;
                let inner = Arc::downgrade(self);
                st.refit_timer = Some(handle.spawn(async move {
                    tokio::time::sleep(Duration::from_millis(EXCLUSIVE_REFIT_MS)).await;
                    let Some(inner) = inner.upgrade() else {
                        return;
                    };
                    {
                        let mut st = inner.st.lock();
                        if st.refit_gen != generation {
                            return;
                        }
                        st.refit_timer = None;
                    }
                    inner.refit();
                }));
            }
        }
    }

    /// Electron's setFocusable also shows the window on the taskbar again when it turns focusable (Windows), so the
    /// overlay is taken off it each time.
    fn set_focusable(w: &dyn OverlayWin, focusable: bool) {
        w.set_focusable(focusable);
        w.set_skip_taskbar(true);
    }

    /// Bring the overlay to the foreground (natively, else the window's own focus).
    async fn take_foreground(&self, own: Option<String>) {
        self.st.lock().took_foreground = true;
        let focused = match own {
            Some(own) => self.deps.native.focus(&own).await,
            None => false,
        };
        if !focused {
            if let Some(w) = self.alive() {
                w.focus();
            }
        }
    }

    async fn do_close(self: &Arc<Self>, options: CloseOptions) {
        let log = &self.deps.log;
        let native = &self.deps.native;
        if self.st.lock().ingame_open {
            // The game never lost the foreground: nothing to hide, resume, restore or refocus.
            self.st.lock().ingame_open = false;
            if let Some(ingame) = self.deps.ingame.as_ref().filter(|ingame| ingame.active()) {
                if let Err(err) = ingame.close().await {
                    log.warn_with("overlay: in-game close failed", err);
                }
            }
            self.st.lock().target = None;
            self.set_state(CLOSED_STATE);
            return;
        }
        let w = self.alive();
        if !self.st.lock().current.open && !w.as_ref().is_some_and(|w| w.is_visible()) {
            return;
        }
        self.clear_refit();
        // The game runs again before it gets the foreground back (once more if the host restarted on the first try).
        self.resume_paused().await;
        if self.st.lock().paused.is_some() {
            self.resume_paused().await;
        }
        if self.st.lock().paused.is_some() {
            self.schedule_resume_retry();
        }
        if let Some(w) = &w {
            w.hide();
        }
        let (back, had_foreground) = {
            let mut st = self.st.lock();
            let back = st.target.take();
            let had_foreground = st.took_foreground;
            st.took_foreground = false;
            (back, had_foreground)
        };
        self.set_state(CLOSED_STATE);
        let Some(back) = back else {
            return;
        };
        if options.refocus == Some(false) {
            return;
        }
        if !had_foreground {
            // The game kept the foreground while the overlay was open: nothing to give back, unless an exclusive game
            // lost it after the check on open (it then minimized): restored like below.
            if !back.exclusive {
                return;
            }
            let fg = native.foreground().await;
            if fg.is_some_and(|fg| fg.hwnd == back.hwnd) {
                return;
            }
            log.info(format!(
                "overlay: {} lost the foreground while the overlay was open; restoring it",
                back.program
            ));
        }
        // An exclusive game minimized when it lost the foreground: restore it first (the host only un-minimizes a
        // minimized window, so a maximized windowed game is never touched), then make sure it has the foreground.
        if back.exclusive {
            native.restore(&back.hwnd).await;
        }
        let ok = native.focus(&back.hwnd).await;
        if !ok {
            log.warn(format!(
                "overlay: could not give the foreground back to {}",
                back.program
            ));
        }
    }

    /// A game running under an anti-cheat service is never suspended (it could be flagged or kicked): the overlay
    /// opens over it without pausing it. Running programs that cannot be read count as one, as for Enhanced
    /// Sleep/Wake, and so does a list that takes longer than PAUSE_CHECK_MS: the game then stays unpaused rather than
    /// the overlay waiting. Never fails.
    ///
    /// `exe`: the full path of the program under the overlay, when known.
    ///
    /// The competitive check and the request for the list are made right away, before this returns; what it returns
    /// is the wait for the list.
    fn pause_allowed(&self, t: &OverlayTarget, exe: Option<String>) -> BoxFuture<'static, bool> {
        let log = self.deps.log.clone();
        let program = t.program.clone();
        let blocked = match &self.deps.pause_blocked_by {
            Some(check) => match check(&PauseBlockedTarget {
                program: program.clone(),
                exe,
            }) {
                Ok(blocked) => blocked,
                Err(err) => {
                    // Unknown: not paused, as when the running programs cannot be read.
                    log.warn_with("overlay: competitive check failed", err);
                    return futures::future::ready(false).boxed();
                }
            },
            None => None,
        };
        if let Some(blocked) = blocked.filter(|why| !why.is_empty()) {
            log.info(format!("overlay: {program} not paused ({blocked})"));
            return futures::future::ready(false).boxed();
        }
        let late = tokio::time::sleep(Duration::from_millis(PAUSE_CHECK_MS));
        // Asked for right away.
        // PORT-NOTE: the list cannot fail here (`None` is "unknown"); the TS also took a rejection for unknown.
        let list = (self.deps.running_images)();
        async move {
            let images = tokio::select! {
                biased;
                images = list => images,
                () = late => {
                    log.warn(format!(
                        "overlay: running programs not read in {PAUSE_CHECK_MS} ms; {program} not paused"
                    ));
                    return false;
                }
            };
            let Some(images) = images else {
                log.info(format!(
                    "overlay: running programs unknown; {program} not paused"
                ));
                return false;
            };
            match anti_cheat_running(&images) {
                Some(guard) => {
                    log.info(format!(
                        "overlay: {program} runs with anti-cheat ({guard}); not paused"
                    ));
                    false
                }
                None => true,
            }
        }
        .boxed()
    }

    fn schedule_resume_retry(self: &Arc<Self>) {
        let Ok(handle) = Handle::try_current() else {
            return;
        };
        let mut st = self.st.lock();
        if st.retry_timer.is_some() || st.retries >= RESUME_RETRIES {
            return;
        }
        st.retries += 1;
        st.retry_gen += 1;
        let generation = st.retry_gen;
        let inner = Arc::downgrade(self);
        st.retry_timer = Some(handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(RESUME_RETRY_MS)).await;
            let Some(inner) = inner.upgrade() else {
                return;
            };
            {
                let mut st = inner.st.lock();
                if st.retry_gen != generation {
                    return;
                }
                st.retry_timer = None;
            }
            // On its own task: stopping the timer (dispose) never cuts a resume short.
            let op = {
                let inner = inner.clone();
                async move {
                    inner.resume_paused().await;
                    inner.retry_unless_open();
                }
            };
            detach(inner.serialize(op));
        }));
    }

    async fn save_paused(&self, record: Option<PausedRecord>, trouble: &str) {
        if let Some(store) = &self.deps.paused_store {
            if let Err(err) = store.save(record).await {
                self.deps.log.warn_with(trouble, err);
            }
        }
    }

    async fn resume_paused(&self) {
        let Some(p) = self.st.lock().paused.clone() else {
            return;
        };
        let log = &self.deps.log;
        let result = self
            .deps
            .native
            .pause_process(p.pid, false, Some(p.created))
            .await;
        if !resume_settled(&result) {
            // The host did not answer (timeout, restart): the record stays, so the next close, quit or start tries
            // again.
            log.warn(format!(
                "overlay: {} ({}) could not be resumed: {}; will retry",
                p.program,
                p.pid,
                result.error.as_deref().unwrap_or("unknown")
            ));
            return;
        }
        {
            let mut st = self.st.lock();
            st.paused = None;
            st.retries = 0;
        }
        log.info(format!(
            "overlay: {} {} ({})",
            if result.ok {
                "resumed".to_string()
            } else {
                format!(
                    "no longer needs resuming ({})",
                    result.error.as_deref().unwrap_or("undefined")
                )
            },
            p.program,
            p.pid
        ));
        self.save_paused(None, "overlay: pause record not cleared")
            .await;
    }

    /// After while_running: the program is paused again while the overlay stays open over it; otherwise (closed
    /// meanwhile, or the pause refused) it is left running and its record cleared.
    async fn pause_again(&self, p: PausedRecord) {
        let log = &self.deps.log;
        let wanted = {
            let st = self.st.lock();
            st.current.open && !st.disposed && st.paused.as_ref() == Some(&p)
        };
        let result = if wanted {
            self.deps.native.pause_process(p.pid, true, None).await
        } else {
            PauseResult {
                ok: false,
                created: None,
                error: Some("the overlay is no longer open".to_string()),
            }
        };
        if let Some(created) = result.created.filter(|created| result.ok && *created != 0) {
            let record = PausedRecord {
                created,
                ..p.clone()
            };
            self.st.lock().paused = Some(record.clone());
            if created != p.created {
                self.save_paused(Some(record), "overlay: pause record not saved")
                    .await;
            }
            return;
        }
        log.info(format!(
            "overlay: {} left running ({})",
            p.program,
            result.error.as_deref().unwrap_or("unknown")
        ));
        {
            let mut st = self.st.lock();
            if st.paused.as_ref() == Some(&p) {
                st.paused = None;
            }
        }
        self.save_paused(None, "overlay: pause record not cleared")
            .await;
        let current = self.st.lock().current.clone();
        if current.open {
            self.set_state(OverlayState {
                paused: Some(false),
                ..current
            });
        }
    }

    fn dispose(&self) {
        let (retry, events) = {
            let mut st = self.st.lock();
            st.disposed = true;
            st.retry_gen += 1;
            (st.retry_timer.take(), st.display_events.take())
        };
        if let Some(retry) = retry {
            retry.abort();
        }
        self.clear_refit();
        if let Some(stop) = events {
            stop();
        }
        let w = self.alive();
        {
            let mut st = self.st.lock();
            st.win = None;
            st.target = None;
            st.ingame_open = false;
            st.current = CLOSED_STATE;
        }
        if let Some(w) = w {
            w.destroy();
        }
    }
}

impl OverlayWindow {
    /// Create the hidden window (and start loading it) if it does not exist.
    pub fn create(&self) {
        self.inner.create();
    }

    pub fn open(&self) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        self.inner.serialize(async move { inner.do_open().await })
    }

    pub fn close(
        &self,
        options: Option<CloseOptions>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        self.inner
            .serialize(async move { inner.do_close(options.unwrap_or_default()).await })
    }

    pub fn toggle(&self) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        self.inner.serialize(async move {
            let open = inner.st.lock().current.open;
            if open {
                inner.do_close(CloseOptions::default()).await;
            } else {
                inner.do_open().await;
            }
        })
    }

    pub fn state(&self) -> OverlayState {
        self.inner.st.lock().current.clone()
    }

    pub fn window(&self) -> Option<BrowserWindow> {
        self.inner.alive().and_then(|w| w.browser_window())
    }

    /// Resume a program the overlay paused (quitting PlayOut), leaving the overlay as it is.
    pub fn release_pause(&self) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        self.inner
            .serialize(async move { inner.resume_paused().await })
    }

    /// Take over a pause the last run left behind (paused.json) and resume it, retrying like its own pauses.
    pub fn adopt_paused(&self, record: PausedRecord) -> impl Future<Output = ()> + Send + 'static {
        let inner = self.inner.clone();
        self.inner.serialize(async move {
            {
                let mut st = inner.st.lock();
                if st.paused.is_none() {
                    st.paused = Some(record);
                }
            }
            inner.resume_paused().await;
            inner.retry_unless_open();
        })
    }

    /// Run `work` with the program the overlay paused running again, then pause it again if the overlay is still
    /// open (the overlay's PeerParty invite: the game's own thread must answer it). Without a pause it just runs
    /// `work`. Queued with open and close.
    ///
    /// PORT-NOTE: the TS guarded against a `work` that threw ('the work did not finish'); a Rust future cannot.
    pub fn while_running<T, F, Fut>(&self, work: F) -> impl Future<Output = T> + Send + 'static
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let inner = self.inner.clone();
        self.inner.chain.run(async move {
            let (p, disposed) = {
                let st = inner.st.lock();
                (st.paused.clone(), st.disposed)
            };
            let Some(p) = p.filter(|_| !disposed) else {
                return work().await;
            };
            let resumed = inner
                .deps
                .native
                .pause_process(p.pid, false, Some(p.created))
                .await;
            if !resumed.ok {
                inner.deps.log.warn(format!(
                    "overlay: {} could not run for a moment: {}",
                    p.program,
                    resumed.error.as_deref().unwrap_or("undefined")
                ));
            }
            let out = work().await;
            if resumed.ok {
                inner.pause_again(p).await;
            }
            out
        })
    }

    /// The overlay's own native handle, or `None` before it exists (for is_play_out_window).
    pub fn hwnd(&self) -> Option<String> {
        self.inner.own_hwnd()
    }

    /// The monitor (`\\.\DISPLAYn`) the overlay last opened on, for the display controls; `None` before the first
    /// open.
    pub fn monitor(&self) -> Option<String> {
        self.inner.st.lock().last_monitor.clone()
    }

    pub fn dispose(&self) {
        self.inner.dispose();
    }

    /// Tests: how many timers (the exclusive re-fit, the resume retry) are pending.
    #[cfg(test)]
    pub(crate) fn timer_count(&self) -> usize {
        let st = self.inner.st.lock();
        usize::from(st.refit_timer.is_some()) + usize::from(st.retry_timer.is_some())
    }
}

pub fn create_overlay_window(deps: OverlayWindowDeps) -> OverlayWindow {
    let inner = Arc::new(Inner {
        deps,
        st: Mutex::new(State {
            win: None,
            loaded: futures::future::ready(()).boxed().shared(),
            current: CLOSED_STATE,
            target: None,
            took_foreground: false,
            last_monitor: None,
            ingame_open: false,
            paused: None,
            disposed: false,
            refit_timer: None,
            refit_gen: 0,
            retry_timer: None,
            retry_gen: 0,
            retries: 0,
            display_events: None,
        }),
        chain: OpChain::new(),
    });
    let on_display_change: Arc<dyn Fn() + Send + Sync> = {
        let inner = Arc::downgrade(&inner);
        Arc::new(move || {
            if let Some(inner) = inner.upgrade() {
                inner.refit();
            }
        })
    };
    let display_events = inner.deps.screen.on_display_change(on_display_change);
    inner.st.lock().display_events = display_events;
    OverlayWindow { inner }
}
