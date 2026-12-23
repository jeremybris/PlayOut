use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::overlay::OverlayState;

use super::ingame::session::TryOpenOptions;
use super::overlay_logic::{ForegroundWindow, OverlayDisplay, OverlayScreen, OverlayTarget, Rect};
use super::overlay_window::{
    create_overlay_window, overlay_window_options, CloseOptions, OverlayIngame, OverlayNative,
    OverlayWin, OverlayWindow, OverlayWindowDeps, OverlayWindowEvents, OverlayWindowScreen,
    PauseBlockedTarget, PausedRecord, PausedStore, RunningImagesFn, EXCLUSIVE_REFIT_MS,
    PAUSE_CHECK_MS,
};
use crate::host::{
    AlwaysOnTopLevel, NavigationGuard, NavigationRequest, Unsubscribe, WindowOpenHandler,
    WindowOptions,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{MonitorInfo, PauseResult};

const fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

// --- the fake window ---

struct FakeWin {
    visible: AtomicBool,
    destroyed: AtomicBool,
    focusable: AtomicBool,
    calls: Mutex<Vec<String>>,
    bounds: Mutex<Rect>,
    set_bounds_calls: Mutex<Vec<Rect>>,
    always_on_top_calls: Mutex<Vec<(bool, Option<AlwaysOnTopLevel>)>>,
    set_focusable_calls: Mutex<Vec<bool>>,
    skip_taskbar_calls: Mutex<Vec<bool>>,
    closed: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
    guards: Mutex<Vec<NavigationGuard>>,
}

fn fake_win() -> Arc<FakeWin> {
    Arc::new(FakeWin {
        visible: AtomicBool::new(false),
        destroyed: AtomicBool::new(false),
        focusable: AtomicBool::new(true),
        calls: Mutex::new(Vec::new()),
        bounds: Mutex::new(rect(0, 0, 800, 600)),
        set_bounds_calls: Mutex::new(Vec::new()),
        always_on_top_calls: Mutex::new(Vec::new()),
        set_focusable_calls: Mutex::new(Vec::new()),
        skip_taskbar_calls: Mutex::new(Vec::new()),
        closed: Mutex::new(Vec::new()),
        guards: Mutex::new(Vec::new()),
    })
}

impl FakeWin {
    fn push(&self, call: &str) {
        self.calls.lock().push(call.to_string());
    }

    fn count(&self, call: &str) -> usize {
        self.calls.lock().iter().filter(|c| *c == call).count()
    }

    fn index_of(&self, call: &str) -> Option<usize> {
        self.calls.lock().iter().position(|c| c == call)
    }

    fn last_index_of(&self, call: &str) -> Option<usize> {
        self.calls.lock().iter().rposition(|c| c == call)
    }

    fn visible(&self) -> bool {
        self.visible.load(Ordering::SeqCst)
    }

    fn bounds(&self) -> Rect {
        *self.bounds.lock()
    }

    fn set_bounds_count(&self) -> usize {
        self.set_bounds_calls.lock().len()
    }

    fn fire_closed(&self) {
        let listeners = self.closed.lock().clone();
        for listener in listeners {
            listener();
        }
    }

    /// A navigation to `url`; true when it was prevented.
    fn navigate(&self, url: &str) -> bool {
        let guards = self.guards.lock().clone();
        let request = NavigationRequest {
            url: url.to_string(),
            is_main_frame: true,
            is_redirect: false,
        };
        let mut prevented = false;
        for guard in guards {
            if guard(&request) {
                prevented = true;
            }
        }
        prevented
    }
}

impl OverlayWin for FakeWin {
    fn is_destroyed(&self) -> bool {
        self.destroyed.load(Ordering::SeqCst)
    }

    fn is_visible(&self) -> bool {
        self.visible()
    }

    fn show(&self) {
        self.visible.store(true, Ordering::SeqCst);
        self.push("show");
    }

    fn show_inactive(&self) {
        self.visible.store(true, Ordering::SeqCst);
        self.push("showInactive");
    }

    fn set_focusable(&self, focusable: bool) {
        self.focusable.store(focusable, Ordering::SeqCst);
        self.set_focusable_calls.lock().push(focusable);
        self.push(if focusable {
            "focusable"
        } else {
            "not-focusable"
        });
    }

    fn set_skip_taskbar(&self, skip: bool) {
        self.skip_taskbar_calls.lock().push(skip);
        self.push("skip-taskbar");
    }

    fn hide(&self) {
        self.visible.store(false, Ordering::SeqCst);
        self.push("hide");
    }

    fn focus(&self) {
        self.push("focus");
    }

    fn destroy(&self) {
        self.destroyed.store(true, Ordering::SeqCst);
        self.fire_closed();
    }

    fn set_bounds(&self, bounds: Rect) {
        *self.bounds.lock() = bounds;
        self.set_bounds_calls.lock().push(bounds);
        self.push("bounds");
    }

    fn get_bounds(&self) -> Rect {
        self.bounds()
    }

    fn set_always_on_top(&self, flag: bool, level: Option<AlwaysOnTopLevel>) {
        self.always_on_top_calls.lock().push((flag, level));
        self.push("top");
    }

    fn get_native_window_handle(&self) -> Option<String> {
        Some("1".to_string())
    }

    fn on_closed(&self, listener: Box<dyn Fn() + Send + Sync>) {
        self.closed.lock().push(Arc::from(listener));
    }

    fn set_window_open_handler(&self, _handler: WindowOpenHandler) {}

    fn on_navigation(&self, guard: NavigationGuard) {
        self.guards.lock().push(guard);
    }
}

// --- the fake native host ---

type PauseCall = (i64, bool, Option<i64>);
type PauseImpl = Arc<dyn Fn(i64, bool, Option<i64>) -> PauseResult + Send + Sync>;

fn paused_ok(created: i64) -> PauseResult {
    PauseResult {
        ok: true,
        created: Some(created),
        error: None,
    }
}

fn pause_failed(error: &str) -> PauseResult {
    PauseResult {
        ok: false,
        created: None,
        error: Some(error.to_string()),
    }
}

struct FakeNative {
    /// `mockResolvedValue`.
    fg: Mutex<Option<ForegroundWindow>>,
    /// `mockResolvedValueOnce`.
    fg_once: Mutex<VecDeque<Option<ForegroundWindow>>>,
    foreground_calls: AtomicUsize,
    focus_calls: Mutex<Vec<String>>,
    focus_once: Mutex<VecDeque<bool>>,
    restore_calls: Mutex<Vec<String>>,
    pause_calls: Mutex<Vec<PauseCall>>,
    pause_once: Mutex<VecDeque<PauseResult>>,
    pause_impl: Mutex<PauseImpl>,
    /// Every focus and pause call, in the order they were made (a test may share the list).
    order: Arc<Mutex<Vec<String>>>,
}

impl FakeNative {
    fn focus_calls(&self) -> Vec<String> {
        self.focus_calls.lock().clone()
    }

    fn restore_calls(&self) -> Vec<String> {
        self.restore_calls.lock().clone()
    }

    fn pause_calls(&self) -> Vec<PauseCall> {
        self.pause_calls.lock().clone()
    }

    /// The `pause` argument of every pause_process call.
    fn pause_flags(&self) -> Vec<bool> {
        self.pause_calls().iter().map(|c| c.1).collect()
    }

    fn set_pause(&self, f: impl Fn(i64, bool, Option<i64>) -> PauseResult + Send + Sync + 'static) {
        *self.pause_impl.lock() = Arc::new(f);
    }

    fn pause_once(&self, result: PauseResult) {
        self.pause_once.lock().push_back(result);
    }
}

#[async_trait]
impl OverlayNative for FakeNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        self.foreground_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(once) = self.fg_once.lock().pop_front() {
            return once;
        }
        self.fg.lock().clone()
    }

    async fn focus(&self, hwnd: &str) -> bool {
        self.focus_calls.lock().push(hwnd.to_string());
        self.order.lock().push("focus".to_string());
        self.focus_once.lock().pop_front().unwrap_or(true)
    }

    async fn restore(&self, hwnd: &str) {
        self.restore_calls.lock().push(hwnd.to_string());
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        self.pause_calls.lock().push((pid, pause, created));
        self.order
            .lock()
            .push(if pause { "pause" } else { "resume" }.to_string());
        if let Some(once) = self.pause_once.lock().pop_front() {
            return once;
        }
        let f = self.pause_impl.lock().clone();
        f(pid, pause, created)
    }

    fn hwnd_of(&self, _handle: &str) -> anyhow::Result<String> {
        Ok("100".to_string())
    }
}

// --- the fake screen ---

/// The host's screen with two displays side by side: the primary at 0,0 and the second right of it. `second` can be
/// changed (a mode change) or removed, and `fire` sends a display event to the listeners.
struct FakeScreen {
    primary: Rect,
    second: Mutex<Option<Rect>>,
    listeners: Arc<Mutex<Vec<(u64, Arc<dyn Fn() + Send + Sync>)>>>,
    next_id: AtomicU64,
}

fn fake_screen() -> Arc<FakeScreen> {
    Arc::new(FakeScreen {
        primary: rect(0, 0, 1920, 1080),
        second: Mutex::new(Some(MONITOR2)),
        listeners: Arc::new(Mutex::new(Vec::new())),
        next_id: AtomicU64::new(1),
    })
}

impl FakeScreen {
    fn set_second(&self, second: Option<Rect>) {
        *self.second.lock() = second;
    }

    fn listener_count(&self) -> usize {
        self.listeners.lock().len()
    }

    /// 'display-metrics-changed' or 'display-removed': the overlay hears both the same way.
    fn fire(&self) {
        let listeners: Vec<_> = self.listeners.lock().iter().map(|l| l.1.clone()).collect();
        for listener in listeners {
            listener();
        }
    }
}

impl OverlayScreen for FakeScreen {
    fn get_primary_display(&self) -> OverlayDisplay {
        OverlayDisplay {
            bounds: self.primary,
        }
    }

    fn get_display_matching(&self, r: Rect) -> anyhow::Result<OverlayDisplay> {
        let second = *self.second.lock();
        Ok(OverlayDisplay {
            bounds: match second {
                Some(second) if r.x >= self.primary.x + self.primary.width => second,
                _ => self.primary,
            },
        })
    }

    fn screen_to_dip_rect(&self, r: Rect) -> Option<anyhow::Result<Rect>> {
        Some(Ok(r))
    }
}

impl OverlayWindowScreen for FakeScreen {
    fn on_display_change(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Option<Unsubscribe> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Some(Box::new(move || {
            listeners.lock().retain(|l| l.0 != id);
        }))
    }
}

// --- the rest of the dependencies ---

struct Emitted(Mutex<Vec<OverlayState>>);

impl OverlayWindowEvents for Emitted {
    fn emit(&self, state: &OverlayState) {
        self.0.lock().push(state.clone());
    }
}

#[derive(Default)]
struct FakeStore {
    saved: Mutex<Vec<Option<PausedRecord>>>,
}

impl FakeStore {
    fn saved(&self) -> Vec<Option<PausedRecord>> {
        self.saved.lock().clone()
    }

    /// `saved.at(-1)` (the outer `None`: nothing was saved).
    fn last(&self) -> Option<Option<PausedRecord>> {
        self.saved.lock().last().cloned()
    }
}

#[async_trait]
impl PausedStore for FakeStore {
    async fn save(&self, record: Option<PausedRecord>) -> anyhow::Result<()> {
        self.saved.lock().push(record);
        Ok(())
    }
}

struct FakeIngame {
    /// What try_open answers.
    inside: bool,
    throws: AtomicBool,
    shown: AtomicBool,
    try_open_calls: Mutex<Vec<(OverlayTarget, ForegroundWindow, TryOpenOptions)>>,
    close_calls: AtomicUsize,
}

#[async_trait]
impl OverlayIngame for FakeIngame {
    async fn try_open(
        &self,
        target: &OverlayTarget,
        fg: &ForegroundWindow,
        options: TryOpenOptions,
    ) -> anyhow::Result<bool> {
        self.try_open_calls
            .lock()
            .push((target.clone(), fg.clone(), options));
        if self.throws.load(Ordering::SeqCst) {
            return Err(anyhow!("boom"));
        }
        self.shown.store(self.inside, Ordering::SeqCst);
        Ok(self.inside)
    }

    async fn close(&self) -> anyhow::Result<()> {
        self.close_calls.fetch_add(1, Ordering::SeqCst);
        self.shown.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn active(&self) -> bool {
        self.shown.load(Ordering::SeqCst)
    }
}

const MONITOR2: Rect = rect(1920, 0, 1920, 1080);

fn game() -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "500".to_string(),
        pid: 7,
        exe: "D:\\Games\\Game.exe".to_string(),
        title: "Game".to_string(),
        rect: MONITOR2,
        monitor: Some(MonitorInfo {
            device: "\\\\.\\DISPLAY2".to_string(),
            rect: MONITOR2,
            work_area: MONITOR2,
        }),
        fullscreen: true,
        exclusive: false,
    }
}

fn exclusive_game() -> ForegroundWindow {
    ForegroundWindow {
        exclusive: true,
        ..game()
    }
}

fn game_with_hwnd(hwnd: &str) -> ForegroundWindow {
    ForegroundWindow {
        hwnd: hwnd.to_string(),
        ..game()
    }
}

fn images(names: &[&str]) -> RunningImagesFn {
    let set: HashSet<String> = names.iter().map(|n| n.to_string()).collect();
    Arc::new(move || {
        let set = set.clone();
        async move { Some(set) }.boxed()
    })
}

type PauseBlockedBy =
    Arc<dyn Fn(&PauseBlockedTarget) -> anyhow::Result<Option<String>> + Send + Sync>;

/// What a test changes on the dependencies before the overlay is made (the TS tests wrote into `s.deps`).
#[derive(Default)]
struct Opts {
    pause_game: Option<bool>,
    store: bool,
    running_images: Option<RunningImagesFn>,
    pause_blocked_by: Option<PauseBlockedBy>,
    /// The in-game overlay, answering this to try_open.
    ingame: Option<bool>,
    /// The list the native calls are written to, when the test writes to it as well.
    order: Option<Arc<Mutex<Vec<String>>>>,
}

struct Setup {
    overlay: OverlayWindow,
    wins: Arc<Mutex<Vec<Arc<FakeWin>>>>,
    native: Arc<FakeNative>,
    emitted: Arc<Emitted>,
    running: Arc<Mutex<Option<String>>>,
    screen: Arc<FakeScreen>,
    loads: Arc<AtomicUsize>,
    store: Arc<FakeStore>,
    ingame: Arc<FakeIngame>,
}

impl Setup {
    fn win(&self, index: usize) -> Arc<FakeWin> {
        self.wins.lock()[index].clone()
    }

    fn win_count(&self) -> usize {
        self.wins.lock().len()
    }

    fn emitted(&self) -> Vec<OverlayState> {
        self.emitted.0.lock().clone()
    }
}

fn setup_with(fg: Option<ForegroundWindow>, opts: Opts) -> Setup {
    let wins: Arc<Mutex<Vec<Arc<FakeWin>>>> = Arc::new(Mutex::new(Vec::new()));
    let emitted = Arc::new(Emitted(Mutex::new(Vec::new())));
    let running: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let screen = fake_screen();
    let loads = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(FakeStore::default());
    let ingame = Arc::new(FakeIngame {
        inside: opts.ingame.unwrap_or(false),
        throws: AtomicBool::new(false),
        shown: AtomicBool::new(false),
        try_open_calls: Mutex::new(Vec::new()),
        close_calls: AtomicUsize::new(0),
    });
    let native = Arc::new(FakeNative {
        fg: Mutex::new(fg),
        fg_once: Mutex::new(VecDeque::new()),
        foreground_calls: AtomicUsize::new(0),
        focus_calls: Mutex::new(Vec::new()),
        focus_once: Mutex::new(VecDeque::new()),
        restore_calls: Mutex::new(Vec::new()),
        pause_calls: Mutex::new(Vec::new()),
        pause_once: Mutex::new(VecDeque::new()),
        pause_impl: Mutex::new(Arc::new(
            |_pid: i64, _pause: bool, _created: Option<i64>| paused_ok(1234),
        )),
        order: opts.order.clone().unwrap_or_default(),
    });
    let deps = OverlayWindowDeps {
        log: Logger::silent(),
        load: {
            let loads = loads.clone();
            Arc::new(move |_win: Arc<dyn OverlayWin>| {
                loads.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }.boxed()
            })
        },
        native: native.clone(),
        screen: screen.clone(),
        events: emitted.clone(),
        pause_game: opts
            .pause_game
            .map(|on| Arc::new(move || on) as Arc<dyn Fn() -> bool + Send + Sync>),
        running_images: opts
            .running_images
            .unwrap_or_else(|| images(&["game.exe", "explorer.exe"])),
        pause_blocked_by: opts.pause_blocked_by,
        paused_store: opts.store.then(|| store.clone() as Arc<dyn PausedStore>),
        sleep: Some(Arc::new(|_ms: u64| async {}.boxed())),
        own_pid: Some(1),
        running: {
            let running = running.clone();
            Arc::new(move || running.lock().clone())
        },
        is_play_out_window: Arc::new(|h: &str| h == "100" || h == "101"),
        create_window: Some({
            let wins = wins.clone();
            Arc::new(move |_options: WindowOptions| {
                let w = fake_win();
                wins.lock().push(w.clone());
                Ok(w as Arc<dyn OverlayWin>)
            })
        }),
        ingame: opts
            .ingame
            .map(|_| ingame.clone() as Arc<dyn OverlayIngame>),
        is_app_url: Some(Arc::new(|url: &str| url.starts_with("file:///app/"))),
    };
    Setup {
        overlay: create_overlay_window(deps),
        wins,
        native,
        emitted,
        running,
        screen,
        loads,
        store,
        ingame,
    }
}

fn setup() -> Setup {
    setup_with(Some(game()), Opts::default())
}

fn setup_fg(fg: Option<ForegroundWindow>) -> Setup {
    setup_with(fg, Opts::default())
}

fn pausing() -> Opts {
    Opts {
        pause_game: Some(true),
        store: true,
        ..Opts::default()
    }
}

fn state(open: bool) -> OverlayState {
    OverlayState {
        open,
        ..Default::default()
    }
}

fn over_program(program: &str) -> OverlayState {
    OverlayState {
        open: true,
        program: Some(program.to_string()),
        ..Default::default()
    }
}

fn record() -> PausedRecord {
    PausedRecord {
        pid: 7,
        created: 1234,
        program: "Game.exe".to_string(),
    }
}

/// Let the tasks that are ready run.
async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

// --- overlayWindowOptions ---

#[test]
fn overlay_window_options_is_a_transparent_frameless_fixed_window_with_the_app_preload() {
    let o = overlay_window_options();
    assert!(!o.show);
    assert!(!o.frame);
    assert!(o.transparent);
    assert_eq!(o.background_color.as_deref(), Some("#00000000"));
    assert!(!o.resizable);
    assert!(!o.movable);
    assert!(o.skip_taskbar);
    assert!(o.focusable);
    assert!(!o.has_shadow);
    // `preload`, `sandbox` and `contextIsolation` have no counterpart (no preload bridge, no Node in the page).
    assert!(!o.web_preferences.background_throttling);
}

// --- createOverlayWindow ---

#[tokio::test]
async fn creates_the_window_once_and_loads_it() {
    let s = setup();
    s.overlay.create();
    s.overlay.create();
    assert_eq!(s.win_count(), 1);
    assert_eq!(s.loads.load(Ordering::SeqCst), 1);
    assert_eq!(s.overlay.state(), state(false));
    assert_eq!(s.overlay.hwnd().as_deref(), Some("100"));
}

#[tokio::test]
async fn opens_on_the_game_monitor_on_top_focused_natively() {
    let s = setup();
    s.overlay.open().await;
    let w = s.win(0);
    assert!(w.set_bounds_calls.lock().contains(&MONITOR2));
    assert!(w
        .always_on_top_calls
        .lock()
        .contains(&(true, Some(AlwaysOnTopLevel::ScreenSaver))));
    assert!(w.index_of("top").expect("top") < w.index_of("show").expect("show"));
    assert!(s.native.focus_calls().contains(&"100".to_string()));
    assert_eq!(w.count("focus"), 0);
    assert_eq!(s.overlay.state(), over_program("Game.exe"));
    assert_eq!(s.emitted(), vec![over_program("Game.exe")]);
}

#[tokio::test]
async fn names_the_running_game() {
    let s = setup();
    *s.running.lock() = Some("g1".to_string());
    s.overlay.open().await;
    assert_eq!(
        s.overlay.state(),
        OverlayState {
            open: true,
            game_id: Some("g1".to_string()),
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn falls_back_to_win_focus_when_native_focus_fails() {
    let s = setup();
    s.native.focus_once.lock().push_back(false);
    s.overlay.open().await;
    assert!(s.win(0).count("focus") > 0);
}

#[tokio::test]
async fn still_opens_on_the_primary_display_without_a_foreground_window() {
    let s = setup_fg(None);
    s.overlay.open().await;
    assert!(s
        .win(0)
        .set_bounds_calls
        .lock()
        .contains(&rect(0, 0, 1920, 1080)));
    assert_eq!(s.overlay.state(), state(true));
    s.overlay.close(None).await;
    // only the overlay's own focus
    assert_eq!(s.native.focus_calls().len(), 1);
}

#[tokio::test]
async fn gives_the_foreground_back_on_close() {
    let s = setup();
    s.overlay.open().await;
    s.overlay.close(None).await;
    assert!(!s.win(0).visible());
    assert!(s.native.restore_calls().is_empty());
    assert_eq!(
        s.native.focus_calls().last().map(String::as_str),
        Some("500")
    );
    assert_eq!(s.emitted().last(), Some(&state(false)));
}

#[tokio::test]
async fn takes_the_foreground_over_a_windowed_game_staying_off_the_taskbar() {
    let s = setup();
    s.overlay.open().await;
    let w = s.win(0);
    assert!(w.focusable.load(Ordering::SeqCst));
    assert!(w.count("show") > 0);
    assert_eq!(w.count("showInactive"), 0);
    assert!(
        w.index_of("focusable").expect("focusable")
            < w.index_of("skip-taskbar").expect("skip-taskbar")
    );
}

#[tokio::test]
async fn never_takes_the_foreground_from_an_exclusive_full_screen_game_that_keeps_it() {
    let s = setup_fg(Some(exclusive_game()));
    s.overlay.open().await;
    let w = s.win(0);
    assert!(
        w.index_of("not-focusable").expect("not-focusable")
            < w.index_of("showInactive").expect("showInactive")
    );
    assert!(w.skip_taskbar_calls.lock().contains(&true));
    assert_eq!(w.count("show"), 0);
    assert!(s.native.focus_calls().is_empty());
    assert_eq!(w.count("focus"), 0);
    s.overlay.close(None).await;
    assert!(s.native.focus_calls().is_empty());
    assert!(s.native.restore_calls().is_empty());
}

#[tokio::test]
async fn takes_the_foreground_once_an_exclusive_game_lost_it_anyway_and_restores_the_game_on_close()
{
    let s = setup_fg(Some(exclusive_game()));
    // On open the game is in front; it then minimizes (true exclusive mode) and another window is.
    s.native.fg_once.lock().push_back(Some(exclusive_game()));
    *s.native.fg.lock() = Some(game_with_hwnd("900"));
    s.overlay.open().await;
    let w = s.win(0);
    assert_eq!(w.set_focusable_calls.lock().last(), Some(&true));
    assert!(
        w.last_index_of("focusable").expect("focusable")
            < w.last_index_of("skip-taskbar").expect("skip-taskbar")
    );
    assert!(s.native.focus_calls().contains(&"100".to_string()));
    s.overlay.close(None).await;
    assert!(s.native.restore_calls().contains(&"500".to_string()));
    assert_eq!(
        s.native.focus_calls().last().map(String::as_str),
        Some("500")
    );
}

#[tokio::test]
async fn restores_an_exclusive_game_that_lost_the_foreground_only_after_the_open() {
    let s = setup_fg(Some(exclusive_game()));
    s.overlay.open().await;
    *s.native.fg.lock() = Some(game_with_hwnd("900"));
    s.overlay.close(None).await;
    assert!(s.native.restore_calls().contains(&"500".to_string()));
}

#[tokio::test]
async fn pauses_an_exclusive_game_it_keeps_the_foreground_for_at_once() {
    let s = setup_with(
        Some(exclusive_game()),
        Opts {
            pause_game: Some(true),
            ..Opts::default()
        },
    );
    s.overlay.open().await;
    assert!(s.native.pause_calls().contains(&(7, true, None)));
    assert!(s.native.focus_calls().is_empty());
}

#[tokio::test]
async fn does_not_refocus_when_asked_not_to() {
    let s = setup();
    s.overlay.open().await;
    s.overlay
        .close(Some(CloseOptions {
            refocus: Some(false),
        }))
        .await;
    assert_eq!(s.native.focus_calls().len(), 1);
}

#[tokio::test]
async fn does_not_keep_a_playout_window_as_the_target() {
    let s = setup_fg(Some(game_with_hwnd("101")));
    s.overlay.open().await;
    assert_eq!(s.overlay.state(), state(true));
    s.overlay.close(None).await;
    assert_eq!(s.native.focus_calls().len(), 1);
}

#[tokio::test]
async fn serializes_double_opens_and_toggles() {
    let s = setup();
    futures::join!(
        s.overlay.open(),
        s.overlay.open(),
        s.overlay.toggle(),
        s.overlay.toggle()
    );
    // open, (open: no-op), toggle -> close, toggle -> open
    assert_eq!(s.native.foreground_calls.load(Ordering::SeqCst), 2);
    assert!(s.overlay.state().open);
    assert_eq!(
        s.emitted().iter().map(|e| e.open).collect::<Vec<_>>(),
        vec![true, false, true]
    );
}

#[tokio::test]
async fn ignores_a_close_when_already_closed() {
    let s = setup();
    s.overlay.close(None).await;
    assert!(s.emitted().is_empty());
    assert!(s.native.focus_calls().is_empty());
}

#[tokio::test]
async fn keeps_working_after_a_failing_native_call() {
    // PORT-NOTE: the native calls cannot fail here; a foreground lookup that failed answers `None` and a focus
    // that failed `false` (what the TS made of a rejection).
    let s = setup();
    s.native.fg_once.lock().push_back(None);
    s.overlay.open().await;
    assert_eq!(s.overlay.state(), state(true));
    s.native.focus_once.lock().push_back(false);
    s.overlay.close(None).await;
    s.overlay.open().await;
    assert_eq!(s.overlay.state(), over_program("Game.exe"));
}

#[tokio::test]
async fn recreates_the_window_after_it_was_closed_from_outside() {
    let s = setup();
    s.overlay.open().await;
    s.win(0).destroy();
    assert_eq!(s.overlay.state(), state(false));
    assert!(s.overlay.window().is_none());
    assert!(s.overlay.hwnd().is_none());
    s.overlay.open().await;
    assert_eq!(s.win_count(), 2);
    assert!(s.overlay.state().open);
}

#[tokio::test]
async fn blocks_navigation_away_from_the_app() {
    let s = setup();
    s.overlay.create();
    assert!(s.win(0).navigate("https://evil.example/"));
    assert!(!s.win(0).navigate("file:///app/index.html?overlay=1"));
}

#[tokio::test]
async fn re_fits_the_open_overlay_when_its_display_changes_mode() {
    let s = setup();
    s.overlay.open().await;
    let w = s.win(0);
    assert_eq!(w.bounds(), MONITOR2);
    s.screen.set_second(Some(rect(1920, 0, 2560, 1440)));
    s.screen.fire();
    assert_eq!(
        w.set_bounds_calls.lock().last(),
        Some(&rect(1920, 0, 2560, 1440))
    );
    assert_eq!(w.bounds(), rect(1920, 0, 2560, 1440));
}

#[tokio::test]
async fn moves_the_open_overlay_to_the_remaining_display_when_its_monitor_is_removed() {
    let s = setup();
    s.overlay.open().await;
    let w = s.win(0);
    s.screen.set_second(None);
    s.screen.fire();
    assert_eq!(w.bounds(), s.screen.primary);
}

#[tokio::test]
async fn leaves_the_bounds_alone_when_nothing_changed_and_while_closed() {
    let s = setup();
    s.overlay.open().await;
    let w = s.win(0);
    let before = w.set_bounds_count();
    s.screen.fire();
    assert_eq!(w.set_bounds_count(), before);
    s.overlay.close(None).await;
    s.screen.set_second(Some(rect(1920, 0, 2560, 1440)));
    s.screen.fire();
    assert_eq!(w.set_bounds_count(), before);
}

#[tokio::test(start_paused = true)]
async fn re_fits_once_after_opening_over_an_exclusive_game_whose_mode_goes_away() {
    // The game holds 1280x720 on the second monitor while the overlay reads the bounds.
    let game_mode = rect(1920, 0, 1280, 720);
    let in_game_mode = || ForegroundWindow {
        exclusive: true,
        rect: game_mode,
        monitor: Some(MonitorInfo {
            device: "\\\\.\\DISPLAY2".to_string(),
            rect: game_mode,
            work_area: game_mode,
        }),
        ..game()
    };
    let s = setup_fg(Some(in_game_mode()));
    s.screen.set_second(Some(game_mode));
    // It loses the foreground anyway (true exclusive mode) and minimizes.
    s.native.fg_once.lock().push_back(Some(in_game_mode()));
    *s.native.fg.lock() = Some(game_with_hwnd("900"));
    s.overlay.open().await;
    let w = s.win(0);
    assert_eq!(w.bounds(), game_mode);
    // The game minimizes and the monitor goes back to its desktop mode; no display event reaches us.
    s.screen.set_second(Some(MONITOR2));
    tokio::time::sleep(Duration::from_millis(EXCLUSIVE_REFIT_MS - 1)).await;
    settle().await;
    assert_eq!(w.bounds(), game_mode);
    tokio::time::sleep(Duration::from_millis(1)).await;
    settle().await;
    assert_eq!(w.bounds(), MONITOR2);
    assert_eq!(s.overlay.timer_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn drops_the_pending_exclusive_re_fit_when_the_overlay_closes_first() {
    let s = setup_fg(Some(exclusive_game()));
    s.overlay.open().await;
    s.overlay.close(None).await;
    assert_eq!(s.overlay.timer_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn does_not_schedule_a_re_fit_over_a_windowed_game() {
    let s = setup();
    s.overlay.open().await;
    assert_eq!(s.overlay.timer_count(), 0);
}

#[tokio::test]
async fn stops_listening_to_display_events_on_dispose() {
    // One listener hears both 'display-metrics-changed' and 'display-removed' here.
    let s = setup();
    assert_eq!(s.screen.listener_count(), 1);
    s.overlay.dispose();
    assert_eq!(s.screen.listener_count(), 0);
}

#[tokio::test]
async fn does_nothing_after_dispose() {
    let s = setup();
    s.overlay.create();
    s.overlay.dispose();
    assert!(s.win(0).is_destroyed());
    s.overlay.open().await;
    assert_eq!(s.win_count(), 1);
    assert_eq!(s.overlay.state(), state(false));
}

#[tokio::test]
async fn pauses_the_program_it_opens_over_and_resumes_it_before_giving_the_foreground_back() {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    assert!(s.native.pause_calls().contains(&(7, true, None)));
    let now = s.overlay.state();
    assert!(now.open);
    assert_eq!(now.paused, Some(true));
    assert_eq!(s.store.saved(), vec![Some(record())]);
    s.overlay.close(None).await;
    assert_eq!(s.native.pause_calls().last(), Some(&(7, false, Some(1234))));
    assert_eq!(s.store.last(), Some(None));
    let order = s.native.order.lock().clone();
    let last_resume = order.iter().rposition(|c| c == "resume").expect("a resume");
    let last_focus = order.iter().rposition(|c| c == "focus").expect("a focus");
    assert!(last_resume < last_focus);
}

#[tokio::test]
async fn does_not_pause_when_the_setting_is_off_or_over_playout_or_the_shell() {
    let off = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(false),
            ..Opts::default()
        },
    );
    off.overlay.open().await;
    assert!(off.native.pause_calls().is_empty());

    let shell = setup_with(
        Some(ForegroundWindow {
            exe: "C:\\Windows\\explorer.exe".to_string(),
            ..game()
        }),
        Opts {
            pause_game: Some(true),
            ..Opts::default()
        },
    );
    shell.overlay.open().await;
    assert!(shell.native.pause_calls().is_empty());
}

#[tokio::test]
async fn opens_over_a_game_under_anti_cheat_without_pausing_it_and_when_the_running_programs_are_unknown(
) {
    // PORT-NOTE: the TS had a third list, one that threw ('tasklist failed'); the list cannot fail here, and a
    // failure to read it is the `None` of the second one.
    let lists: Vec<RunningImagesFn> = vec![
        images(&["game.exe", "easyanticheat.exe"]),
        Arc::new(|| async { None }.boxed()),
    ];
    for running_images in lists {
        let s = setup_with(
            Some(game()),
            Opts {
                running_images: Some(running_images),
                ..pausing()
            },
        );
        s.overlay.open().await;
        assert_eq!(s.overlay.state(), over_program("Game.exe"));
        assert!(s.win(0).visible());
        assert!(s.native.pause_calls().is_empty());
        assert!(s.store.saved().is_empty());
        s.overlay.close(None).await;
        assert!(s.native.pause_calls().is_empty());
        assert_eq!(
            s.native.focus_calls().last().map(String::as_str),
            Some("500")
        );
    }
}

#[tokio::test]
async fn never_pauses_a_competitive_online_game_nor_when_that_check_fails_pauses_any_other_game() {
    let checks: Vec<PauseBlockedBy> = vec![
        Arc::new(|target: &PauseBlockedTarget| {
            Ok((target.program == "Game.exe"
                && target.exe.as_deref().is_some_and(|e| !e.is_empty()))
            .then(|| "Arena is a competitive online game".to_string()))
        }),
        Arc::new(|_target: &PauseBlockedTarget| Err(anyhow!("library unreadable"))),
    ];
    for pause_blocked_by in checks {
        let s = setup_with(
            Some(game()),
            Opts {
                pause_game: Some(true),
                running_images: Some(images(&["game.exe"])),
                pause_blocked_by: Some(pause_blocked_by),
                ..Opts::default()
            },
        );
        s.overlay.open().await;
        assert_eq!(s.overlay.state(), over_program("Game.exe"));
        assert!(s.native.pause_calls().is_empty());
        s.overlay.close(None).await;
    }
    let other = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            running_images: Some(images(&["game.exe"])),
            pause_blocked_by: Some(Arc::new(|_target: &PauseBlockedTarget| Ok(None))),
            ..Opts::default()
        },
    );
    other.overlay.open().await;
    assert!(other
        .native
        .pause_calls()
        .iter()
        .any(|call| call.1 && call.2.is_none()));
}

#[tokio::test(start_paused = true)]
async fn gives_up_on_the_pause_and_still_closes_when_the_running_programs_are_never_read() {
    let asked = Arc::new(AtomicUsize::new(0));
    let s = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            running_images: Some({
                let asked = asked.clone();
                Arc::new(move || {
                    asked.fetch_add(1, Ordering::SeqCst);
                    futures::future::pending().boxed()
                })
            }),
            ..Opts::default()
        },
    );
    // Both take their place in the queue now, the close behind the open.
    let opened = tokio::spawn(s.overlay.open());
    let closed = tokio::spawn(s.overlay.close(None));
    tokio::time::sleep(Duration::from_millis(PAUSE_CHECK_MS - 1)).await;
    settle().await;
    // The overlay is up and the list was asked for before the pause step; the close waits behind the open.
    assert!(s.win(0).visible());
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(!closed.is_finished());
    tokio::time::sleep(Duration::from_millis(1)).await;
    opened.await.expect("the open");
    closed.await.expect("the close");
    assert!(s.native.pause_calls().is_empty());
    assert_eq!(s.overlay.state(), state(false));
    assert!(!s.win(0).visible());
    assert_eq!(
        s.native.focus_calls().last().map(String::as_str),
        Some("500")
    );
    assert_eq!(s.overlay.timer_count(), 0);
}

#[tokio::test]
async fn reads_the_running_programs_while_the_overlay_takes_the_foreground() {
    let order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let s = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            running_images: Some({
                let order = order.clone();
                Arc::new(move || {
                    order.lock().push("list".to_string());
                    async { Some(HashSet::from(["game.exe".to_string()])) }.boxed()
                })
            }),
            order: Some(order.clone()),
            ..Opts::default()
        },
    );
    s.overlay.open().await;
    let seen: Vec<String> = order
        .lock()
        .iter()
        .filter(|c| *c == "list" || *c == "focus")
        .cloned()
        .collect();
    assert_eq!(seen, vec!["list".to_string(), "focus".to_string()]);
    assert!(s.native.pause_calls().contains(&(7, true, None)));
    s.overlay.close(None).await;
}

#[tokio::test]
async fn resumes_a_paused_program_on_quit_release_pause_and_keeps_the_state_when_pausing_is_refused(
) {
    let s = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            ..Opts::default()
        },
    );
    s.native.pause_once(pause_failed("access"));
    s.overlay.open().await;
    assert_eq!(s.overlay.state().paused, None);
    s.overlay.close(None).await;

    let t = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            ..Opts::default()
        },
    );
    t.overlay.open().await;
    t.overlay.release_pause().await;
    assert_eq!(t.native.pause_calls().last(), Some(&(7, false, Some(1234))));
}

#[tokio::test]
async fn resumes_the_game_when_the_overlay_window_is_closed_from_outside_alt_f4() {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    s.win(0).destroy();
    // queued after the resume the close started
    s.overlay.release_pause().await;
    let resumes: Vec<PauseCall> = s
        .native
        .pause_calls()
        .into_iter()
        .filter(|c| !c.1)
        .collect();
    assert_eq!(resumes, vec![(7, false, Some(1234))]);
    assert_eq!(s.store.last(), Some(None));
}

#[tokio::test]
async fn keeps_the_record_when_a_resume_is_not_answered_and_tries_again_before_pausing_anything_else(
) {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    s.native.pause_once(pause_failed("timeout"));
    s.native.pause_once(pause_failed("timeout"));
    s.overlay.close(None).await;
    assert_eq!(s.store.last(), Some(Some(record())));

    // The next open resumes it first, then pauses again: never suspended twice.
    s.overlay.open().await;
    assert_eq!(
        s.native.pause_flags(),
        vec![true, false, false, false, true]
    );
    s.overlay.close(None).await;
    assert_eq!(s.store.last(), Some(None));
}

#[tokio::test]
async fn takes_over_a_pause_left_by_the_last_run_and_never_pauses_another_over_it() {
    let s = setup_with(Some(game()), pausing());
    s.native.set_pause(|_pid, pause, _created| {
        if pause {
            paused_ok(1234)
        } else {
            pause_failed("timeout")
        }
    });
    s.overlay
        .adopt_paused(PausedRecord {
            pid: 99,
            created: 5,
            program: "Old.exe".to_string(),
        })
        .await;
    s.overlay.open().await;
    // The leftover is tried again first, still unanswered: nothing new is paused over it.
    assert_eq!(
        s.native.pause_calls(),
        vec![(99, false, Some(5)), (99, false, Some(5))]
    );
    assert!(s.store.saved().is_empty());
    s.native.set_pause(|_pid, _pause, _created| paused_ok(5));
    s.overlay.close(None).await;
    assert_eq!(s.native.pause_calls().last(), Some(&(99, false, Some(5))));
    assert_eq!(s.store.last(), Some(None));
    s.overlay.dispose();
}

#[tokio::test]
async fn tries_a_resume_once_more_on_close_when_the_first_try_was_not_answered() {
    let s = setup_with(
        Some(game()),
        Opts {
            pause_game: Some(true),
            ..Opts::default()
        },
    );
    s.overlay.open().await;
    s.native.pause_once(pause_failed("timeout"));
    s.overlay.close(None).await;
    assert_eq!(s.native.pause_flags(), vec![true, false, false]);
    assert_eq!(s.overlay.state(), state(false));
}

#[tokio::test]
async fn drops_the_record_when_the_paused_process_is_gone() {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    s.native.pause_once(pause_failed("gone"));
    s.overlay.close(None).await;
    assert_eq!(s.store.last(), Some(None));
    s.overlay.release_pause().await;
    assert_eq!(s.native.pause_calls().iter().filter(|c| !c.1).count(), 1);
}

// --- createOverlayWindow with the in-game overlay ---

fn with_ingame(fg: Option<ForegroundWindow>, inside: bool, opts: Opts) -> Setup {
    setup_with(
        fg,
        Opts {
            ingame: Some(inside),
            ..opts
        },
    )
}

fn pause_on() -> Opts {
    Opts {
        pause_game: Some(true),
        ..Opts::default()
    }
}

#[tokio::test]
async fn ingame_opens_inside_an_exclusive_game_no_window_shown_no_focus_no_pause() {
    let s = with_ingame(Some(exclusive_game()), true, pause_on());
    s.overlay.open().await;
    {
        let calls = s.ingame.try_open_calls.lock();
        assert_eq!(calls.len(), 1);
        let (target, fg, options) = &calls[0];
        assert_eq!(target.pid, 7);
        assert_eq!(target.hwnd, "500");
        assert!(target.exclusive);
        assert_eq!(fg.exe, game().exe);
        assert_eq!(*options, TryOpenOptions { hold: true });
    }
    let w = s.win(0);
    assert_eq!(w.count("show"), 0);
    assert_eq!(w.count("showInactive"), 0);
    assert_eq!(w.set_bounds_count(), 0);
    assert!(s.native.focus_calls().is_empty());
    assert!(s.native.pause_calls().is_empty());
    let inside = OverlayState {
        open: true,
        program: Some("Game.exe".to_string()),
        ingame: Some(true),
        paused: Some(true),
        ..Default::default()
    };
    assert_eq!(s.overlay.state(), inside);
    assert_eq!(s.emitted().last(), Some(&inside));

    // A second open while shown inside does nothing; toggle closes.
    s.overlay.open().await;
    assert_eq!(s.ingame.try_open_calls.lock().len(), 1);
    s.overlay.toggle().await;
    assert_eq!(s.ingame.close_calls.load(Ordering::SeqCst), 1);
    assert_eq!(s.overlay.state(), state(false));
    assert!(s.native.restore_calls().is_empty());
    assert!(s.native.focus_calls().is_empty());
    assert!(s.native.pause_calls().is_empty());
}

#[tokio::test]
async fn ingame_asks_for_no_hold_when_pause_the_game_is_off_or_the_game_runs_under_anti_cheat() {
    let off = with_ingame(
        Some(exclusive_game()),
        true,
        Opts {
            pause_game: Some(false),
            ..Opts::default()
        },
    );
    off.overlay.open().await;
    assert_eq!(
        off.ingame.try_open_calls.lock().last().map(|c| c.2),
        Some(TryOpenOptions { hold: false })
    );
    assert_eq!(
        off.overlay.state(),
        OverlayState {
            open: true,
            program: Some("Game.exe".to_string()),
            ingame: Some(true),
            ..Default::default()
        }
    );

    let guarded = with_ingame(
        Some(exclusive_game()),
        true,
        Opts {
            pause_game: Some(true),
            running_images: Some(images(&["easyanticheat.exe"])),
            ..Opts::default()
        },
    );
    guarded.overlay.open().await;
    assert_eq!(
        guarded.ingame.try_open_calls.lock().last().map(|c| c.2),
        Some(TryOpenOptions { hold: false })
    );
}

#[tokio::test]
async fn ingame_opens_the_window_overlay_exactly_as_before_when_the_in_game_overlay_says_no() {
    let s = with_ingame(Some(exclusive_game()), false, pause_on());
    s.overlay.open().await;
    assert_eq!(s.ingame.try_open_calls.lock().len(), 1);
    let w = s.win(0);
    assert!(w.count("showInactive") > 0);
    assert!(s.native.pause_calls().contains(&(7, true, None)));
    s.overlay.close(None).await;
    assert_eq!(s.ingame.close_calls.load(Ordering::SeqCst), 0);
    assert_eq!(s.native.pause_calls().last(), Some(&(7, false, Some(1234))));
}

#[tokio::test]
async fn ingame_opens_the_window_overlay_when_the_in_game_overlay_throws() {
    let s = with_ingame(Some(exclusive_game()), false, Opts::default());
    s.ingame.throws.store(true, Ordering::SeqCst);
    s.overlay.open().await;
    assert!(s.win(0).count("showInactive") > 0);
    assert!(s.overlay.state().open);
}

#[tokio::test]
async fn ingame_is_never_tried_over_a_windowed_game_or_nothing() {
    let s = with_ingame(Some(game()), true, Opts::default());
    s.overlay.open().await;
    assert!(s.ingame.try_open_calls.lock().is_empty());
    assert!(s.win(0).count("show") > 0);
    let none = with_ingame(None, true, Opts::default());
    none.overlay.open().await;
    assert!(none.ingame.try_open_calls.lock().is_empty());
}

#[tokio::test]
async fn ingame_closes_cleanly_when_the_in_game_overlay_already_ended_by_itself() {
    let s = with_ingame(Some(exclusive_game()), true, Opts::default());
    s.overlay.open().await;
    s.ingame.shown.store(false, Ordering::SeqCst);
    s.overlay
        .close(Some(CloseOptions {
            refocus: Some(true),
        }))
        .await;
    assert_eq!(s.ingame.close_calls.load(Ordering::SeqCst), 0);
    assert_eq!(s.overlay.state(), state(false));
    assert!(s.native.focus_calls().is_empty());
}

/// Not in the TS tests: the hidden window is closed from outside while the in-game overlay is tried.
#[tokio::test]
async fn ingame_stays_closed_when_the_window_is_closed_while_the_open_waits() {
    let slot: Arc<Mutex<Option<Arc<FakeWin>>>> = Arc::new(Mutex::new(None));
    let s = with_ingame(
        Some(exclusive_game()),
        false,
        Opts {
            pause_blocked_by: Some({
                let slot = slot.clone();
                Arc::new(move |_target: &PauseBlockedTarget| {
                    let win = slot.lock().take();
                    if let Some(win) = win {
                        win.destroy();
                    }
                    Ok(None)
                })
            }),
            ..pause_on()
        },
    );
    s.overlay.create();
    *slot.lock() = Some(s.win(0));
    s.overlay.open().await;
    assert_eq!(s.win(0).count("showInactive"), 0);
    assert_eq!(s.overlay.state(), state(false));
    assert!(s.emitted().is_empty());
    assert!(s.native.pause_calls().is_empty());
    // The next open makes a new window.
    s.overlay.open().await;
    assert_eq!(s.win_count(), 2);
    assert!(s.win(1).count("showInactive") > 0);
    assert!(s.overlay.state().open);
}

// --- whileRunning (the PeerParty invite) ---

#[tokio::test]
async fn while_running_lets_the_paused_game_run_for_the_work_then_pauses_it_again_while_the_overlay_stays_open(
) {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    s.native.pause_calls.lock().clear();
    s.native.order.lock().clear();
    let native = s.native.clone();
    let answer = s
        .overlay
        .while_running(move || async move {
            native.order.lock().push("work".to_string());
            "sent"
        })
        .await;
    assert_eq!(answer, "sent");
    assert_eq!(
        *s.native.order.lock(),
        vec![
            "resume".to_string(),
            "work".to_string(),
            "pause".to_string()
        ]
    );
    assert_eq!(
        s.native.pause_calls().first(),
        Some(&(7, false, Some(1234)))
    );
    let now = s.overlay.state();
    assert!(now.open);
    assert_eq!(now.paused, Some(true));
    // Closing resumes it as before.
    s.overlay.close(None).await;
    assert_eq!(s.native.pause_calls().last(), Some(&(7, false, Some(1234))));
    assert_eq!(s.store.last(), Some(None));
}

#[tokio::test]
async fn while_running_leaves_the_game_running_when_it_cannot_be_paused_again() {
    let s = setup_with(Some(game()), pausing());
    s.overlay.open().await;
    s.native.set_pause(|_pid, pause, _created| {
        if pause {
            pause_failed("gone")
        } else {
            paused_ok(1234)
        }
    });
    assert_eq!(s.overlay.while_running(|| async { 1 }).await, 1);
    let now = s.overlay.state();
    assert!(now.open);
    assert_eq!(now.paused, Some(false));
    assert_eq!(s.store.last(), Some(None));
    s.native.pause_calls.lock().clear();
    s.overlay.close(None).await;
    // Nothing left to resume.
    assert!(s.native.pause_calls().is_empty());
}

#[tokio::test]
async fn while_running_just_runs_the_work_when_nothing_is_paused() {
    let s = setup();
    s.overlay.open().await;
    assert_eq!(s.overlay.while_running(|| async { "x" }).await, "x");
    assert!(s.native.pause_calls().is_empty());
}
