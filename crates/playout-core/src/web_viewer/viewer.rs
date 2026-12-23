// The in-app web viewer (docs/ARCHITECTURE.md "Web viewer"): the game page's Steam links (Store, Workshop,
// PCGamingWiki, Guides) shown inside PlayOut's main window, so the user does not leave PlayOut. The page is a child
// view laid over the area the renderer's viewer leaves for it (`set_bounds`), under the renderer's own top bar
// (title, Back, Forward, Reload, Open in browser, Close).
//
// Security: its own in-memory partition (`web-viewer`, apart from PlayOut's and the store sign-in windows'; nothing
// the sites or their trackers store outlives PlayOut, and nobody signs in there) and no way to PlayOut's API (only
// `WindowContent::App` has one). Main-frame navigations stay on the Steam store, the Steam community and
// PCGamingWiki (allow.rs); sub-frames load as in a browser (like images and scripts, they are not host-filtered and
// never leave the page). Any other http(s) link, a new window to one, and a download go to the user's default
// browser only right after the user clicked or typed in the page (once per click, at most one every few seconds);
// otherwise the bar offers it (`held`) and nothing opens by itself. Everything else is blocked. Permission and device
// requests (camera, notifications, HID, USB, serial, Bluetooth, screen capture) are denied.
//
// PORT-NOTE: the TypeScript reached Electron through three small interfaces (`ViewerElectron`, `ViewerView`,
// `ViewerContents`) so its tests could fake them. `crate::host` is that seam here: the view is a `BrowserWindow` of
// kind `ChildView` (made on its parent, so there is no separate attach; `destroy` takes it off and closes it), the
// partition's set-up is `WebPreferences`, and the tests use `FakeHost`.
//
// PORT-NOTE: JavaScript ran all of this on one thread. Here host events, API calls and the event bus come from any
// thread, so: `state` is never locked while the host or a listener is called; `turn` keeps what is told to the
// renderer and to the view in the order it became true; and an `open` that a newer `open` or `close` overtook while
// its view was being made throws that view away.
use std::future::Future;
use std::sync::{Arc, Weak};

use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::web_viewer::{
    steam_link_url, SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerHeld, WebViewerState,
    CLOSED_WEB_VIEWER,
};
use tokio::runtime::Handle;

use crate::host::{
    host, Bounds, BrowserWindow, Host, InputEvent, InputKind, NavigationRequest, Unsubscribe,
    WebPreferences, WindowEvent, WindowKind, WindowOpenDecision, WindowOptions,
};
use crate::logger::Logger;
use crate::scrapers::http::redact_url;

use super::allow::{clamp_scroll, external_href, host_of, web_viewer_decision, WebViewerDecision};

/// In memory (no `persist:`): cookies, storage and cache go with PlayOut.
pub const WEB_VIEWER_PARTITION: &str = "web-viewer";

/// How long after a click or key press in the page a link elsewhere counts as the user's (ms).
pub const GESTURE_WINDOW_MS: i64 = 1500;
/// At most one default-browser launch the page asked for in this long (ms).
pub const OUTSIDE_THROTTLE_MS: i64 = 3000;

pub struct WebViewerDeps {
    /// PlayOut's main window (the viewer lives inside it).
    pub window: Arc<dyn Fn() -> Option<BrowserWindow> + Send + Sync>,
    /// Sends every state change to the renderer (event `web-viewer:state`).
    pub emit: Arc<dyn Fn(WebViewerState) + Send + Sync>,
    pub log: Logger,
    /// Tests; `None`: the program's host.
    pub electron: Option<Arc<dyn Host>>,
    /// Tests; `None`: the system clock (ms).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
}

/// The page that is open.
struct View {
    page: BrowserWindow,
    /// The window it is in.
    host: BrowserWindow,
    kind: SteamLinkKind,
    /// The address it was opened with.
    first_url: String,
    /// Its first load was asked for and the host has not reported it yet.
    ///
    /// PORT-NOTE: Electron's `isLoading()` was true as soon as `loadURL` returned; a host makes the web view first
    /// and says so later. The bar says "loading" from the start, as it did.
    starting: bool,
    /// Ends the listener of the page's events.
    events: Unsubscribe,
}

impl View {
    /// Take the page off PlayOut's window and close it.
    fn discard(self) {
        (self.events)();
        // Its navigation, key and new-window guards stay until the host reports it closed.
        if !self.page.is_destroyed() {
            self.page.destroy();
        }
    }
}

/// `wc.getURL()`.
///
/// PORT-NOTE: Electron named the address being loaded from the moment `loadURL` was called; a host says `''` until
/// the first page is there. The address the viewer was opened with stands in until then.
fn page_url(page: &BrowserWindow, first_url: &str) -> String {
    let url = page.url();
    if url.is_empty() {
        first_url.to_string()
    } else {
        url
    }
}

struct State {
    electron: Option<Arc<dyn Host>>,
    view: Option<View>,
    /// An `open` is making its view: a `close` meanwhile must reach it.
    opening: bool,
    failed: bool,
    bounds: Option<WebViewerBounds>,
    visible: bool,
    current: WebViewerState,
    /// The user's last click or key press in the page, and the last default-browser launch the page asked for.
    gesture_at: Option<i64>,
    outside_at: Option<i64>,
    /// A link elsewhere the page asked for without the user: offered in the bar, never opened by itself.
    held: Option<WebViewerHeld>,
    /// Each open and close counts up: events of a view closed meanwhile are ignored.
    generation: u64,
}

impl State {
    /// Forget the page that is open; the caller discards it once the lock is released.
    fn take_view(&mut self) -> Option<View> {
        self.generation += 1;
        self.failed = false;
        self.held = None;
        self.gesture_at = None;
        self.view.take()
    }

    /// The host reported the page's first load (or that it came to nothing). `true`: that is news.
    fn started(&mut self) -> bool {
        self.view
            .as_mut()
            .is_some_and(|view| std::mem::replace(&mut view.starting, false))
    }
}

struct Inner {
    deps: WebViewerDeps,
    /// The runtime the viewer was made in: a host calls the page's listeners on a thread that may have none.
    runtime: Option<Handle>,
    state: Mutex<State>,
    /// Held while the renderer or the view is told something, so the last thing told is the latest one. Reentrant: a
    /// listener of the state may call the viewer again.
    turn: ReentrantMutex<()>,
}

/// The view itself, hidden and empty until it is placed. No permissions, no devices, no screen capture, no downloads
/// (their address is reported instead).
fn create_view(electron: &Arc<dyn Host>, parent: &BrowserWindow) -> anyhow::Result<BrowserWindow> {
    BrowserWindow::create(
        electron,
        WindowOptions {
            label: "web-viewer".to_string(),
            kind: WindowKind::ChildView,
            parent: Some(parent.id()),
            // Nothing shows before the renderer said where.
            x: Some(0),
            y: Some(0),
            width: Some(0),
            height: Some(0),
            show: false,
            // The bar shows the page's own title only.
            title: String::new(),
            background_color: Some("#1f1f1f".to_string()),
            web_preferences: WebPreferences {
                partition: Some(WEB_VIEWER_PARTITION.to_string()),
                spellcheck: false,
                dev_tools: false,
                deny_permissions: true,
                block_downloads: true,
                ..WebPreferences::default()
            },
            ..WindowOptions::default()
        },
    )
}

fn go_back(page: &BrowserWindow) {
    if page.can_go_back() {
        page.go_back();
    }
}

fn go_forward(page: &BrowserWindow) {
    if page.can_go_forward() {
        page.go_forward();
    }
}

impl Inner {
    fn log(&self) -> &Logger {
        &self.deps.log
    }

    fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    /// Run a task nobody waits for: in the viewer's runtime, else in the current one, else on a thread of its own.
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let task = crate::main_process::log_panic(self.log().clone(), task);
        match self.runtime.clone().or_else(|| Handle::try_current().ok()) {
            Some(handle) => {
                handle.spawn(task);
            }
            None => {
                std::thread::spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(task);
                    }
                });
            }
        }
    }

    /// The open page, unless it is gone.
    fn page(&self) -> Option<BrowserWindow> {
        let page = self.state.lock().view.as_ref().map(|v| v.page.clone())?;
        (!page.is_destroyed()).then_some(page)
    }

    /// The page, while it is still the one opened as `generation`.
    fn live(&self, generation: u64) -> Option<BrowserWindow> {
        let state = self.state.lock();
        if state.generation != generation {
            return None;
        }
        state.view.as_ref().map(|v| v.page.clone())
    }

    fn snapshot(&self) -> WebViewerState {
        let (page, kind, first_url, starting, failed, held) = {
            let state = self.state.lock();
            let Some(view) = &state.view else {
                return CLOSED_WEB_VIEWER;
            };
            (
                view.page.clone(),
                view.kind,
                view.first_url.clone(),
                view.starting,
                state.failed,
                state.held.clone(),
            )
        };
        if page.is_destroyed() {
            return CLOSED_WEB_VIEWER;
        }
        let url = page_url(&page, &first_url);
        let title = page.title();
        WebViewerState {
            open: true,
            kind: Some(kind),
            host: Some(host_of(&url)),
            url: Some(url),
            title: (!title.is_empty()).then_some(title),
            can_go_back: page.can_go_back(),
            can_go_forward: page.can_go_forward(),
            loading: starting || page.is_loading(),
            failed: failed.then_some(true),
            held,
        }
    }

    fn publish(&self) -> WebViewerState {
        let _turn = self.turn.lock();
        let current = self.snapshot();
        self.state.lock().current = current.clone();
        (self.deps.emit)(current.clone());
        current
    }

    fn launch(&self, href: String) {
        let Some(electron) = self.state.lock().electron.clone() else {
            return;
        };
        let log = self.log().clone();
        self.spawn(async move {
            if let Err(err) = electron.open_external(&href).await {
                log.warn_with("web viewer: openExternal failed", format!("{err:#}"));
            }
        });
    }

    /// A link the page wants elsewhere (a navigation, a new window, a download): the default browser gets the
    /// canonical http(s) address (`external_href`), and only right after the user clicked or typed in the page, once
    /// per gesture and at most one every `OUTSIDE_THROTTLE_MS`. Anything else is held for the bar's "Open in browser".
    fn open_outside(&self, url: &str, why: &str) {
        let Some(href) = external_href(url) else {
            self.log()
                .warn(format!("web viewer: {why} to {} blocked", redact_url(url)));
            return;
        };
        let at = self.now();
        let (by_user, offered) = {
            let mut state = self.state.lock();
            let recent_gesture = state
                .gesture_at
                .is_some_and(|gesture| at - gesture <= GESTURE_WINDOW_MS);
            let throttled = state
                .outside_at
                .is_some_and(|outside| at - outside < OUTSIDE_THROTTLE_MS);
            if recent_gesture && !throttled {
                // One click opens one page.
                state.gesture_at = None;
                state.outside_at = Some(at);
                (true, false)
            } else if state.view.is_some() {
                state.held = Some(WebViewerHeld {
                    host: host_of(&href),
                    url: href.clone(),
                });
                (false, true)
            } else {
                (false, false)
            }
        };
        if !by_user {
            self.log().info(format!(
                "web viewer: {why} to {} held (not the user's click)",
                redact_url(&href)
            ));
            if offered {
                self.publish();
            }
            return;
        }
        self.log().info(format!(
            "web viewer: {why} to {} opens in the default browser",
            redact_url(&href)
        ));
        self.launch(href);
    }

    /// The user pressed PlayOut's own "Open in browser" (the page, or a held link).
    fn open_asked(&self, url: &str, why: &str) {
        let Some(href) = external_href(url) else {
            self.log()
                .warn(format!("web viewer: {why} to {} blocked", redact_url(url)));
            return;
        };
        self.log().info(format!(
            "web viewer: {why} to {} opens in the default browser",
            redact_url(&href)
        ));
        self.launch(href);
    }

    fn place_view(&self) {
        let _turn = self.turn.lock();
        let (page, host, bounds) = {
            let state = self.state.lock();
            let (Some(view), Some(bounds)) = (&state.view, state.bounds) else {
                return;
            };
            (view.page.clone(), view.host.clone(), bounds)
        };
        if host.is_destroyed() {
            return;
        }
        let zoom = match host.zoom_factor() {
            zoom if zoom.is_nan() || zoom == 0.0 => 1.0,
            zoom => zoom,
        };
        page.set_bounds(Bounds::rounded(
            bounds.x * zoom,
            bounds.y * zoom,
            bounds.width * zoom,
            bounds.height * zoom,
        ));
    }

    /// Show or hide the page as `set_visible` last said.
    fn apply_visible(&self) {
        let _turn = self.turn.lock();
        let (page, visible) = {
            let state = self.state.lock();
            let Some(view) = &state.view else { return };
            (view.page.clone(), state.visible)
        };
        page.set_visible(visible);
    }

    /// PlayOut's window gets the keyboard back.
    fn focus_window(&self) {
        if let Some(win) = (self.deps.window)() {
            if !win.is_destroyed() {
                win.focus_page();
            }
        }
    }

    /// Take the page away and tell the renderer.
    fn close(&self) {
        let closing = {
            let mut state = self.state.lock();
            if state.view.is_none() && !state.opening {
                return;
            }
            state.opening = false;
            state.take_view()
        };
        if let Some(view) = closing {
            view.discard();
        }
        // The main window gets the keyboard back (the page had it).
        self.focus_window();
        self.publish();
    }

    /// B / Escape in the page: back when it can, else close.
    fn back_or_close(&self) {
        match self.page() {
            Some(page) if page.can_go_back() => page.go_back(),
            _ => self.close(),
        }
    }

    /// Load an address in the page; nobody waits for it.
    fn load(&self, page: &BrowserWindow, url: String) {
        let page = page.clone();
        self.spawn(async move {
            let _ = page.load_url(&url).await;
        });
    }

    /// The load the page was opened for; nobody waits for it.
    fn load_first(self: &Arc<Self>, page: &BrowserWindow, url: String, generation: u64) {
        let page = page.clone();
        let log = self.log().clone();
        let viewer = Arc::downgrade(self);
        self.spawn(async move {
            if let Err(err) = page.load_url(&url).await {
                // The load fails for a failed main-frame load; did-fail-load already said why.
                log.debug(format!("web viewer: loadURL rejected: {err}"));
            }
            // A load that ended without a word from the host is over too.
            let Some(viewer) = viewer.upgrade() else {
                return;
            };
            let news = {
                let mut state = viewer.state.lock();
                state.generation == generation && state.started()
            };
            if news {
                viewer.publish();
            }
        });
    }

    /// The page failed to load, or its process is gone.
    fn fail(&self) {
        {
            let mut state = self.state.lock();
            state.failed = true;
            state.started();
        }
        self.publish();
    }

    fn page_event(&self, event: &WindowEvent, generation: u64) {
        if self.live(generation).is_none() {
            return;
        }
        match event {
            // PORT-NOTE: a replaced page's late start also cleared `failed` in the TypeScript, unseen until the next
            // change; here only the open page's does.
            WindowEvent::DidStartLoading => {
                {
                    let mut state = self.state.lock();
                    state.failed = false;
                    state.started();
                }
                self.publish();
            }
            WindowEvent::DidStopLoading => {
                self.state.lock().started();
                self.publish();
            }
            WindowEvent::DidNavigate { .. }
            | WindowEvent::DidNavigateInPage { .. }
            | WindowEvent::HistoryChanged
            | WindowEvent::PageTitleUpdated { .. } => {
                self.publish();
            }
            WindowEvent::DidFailLoad {
                error_code,
                error_description,
                url,
                is_main_frame,
            } => {
                // -3 is ABORTED: the page navigated away (or the navigation guard stopped it).
                if !*is_main_frame || *error_code == -3 {
                    return;
                }
                self.log().warn(format!(
                    "web viewer: {} failed to load ({error_code} {error_description})",
                    redact_url(url)
                ));
                self.fail();
            }
            WindowEvent::RenderProcessGone { .. } => self.fail(),
            // The user's own clicks in the page, pressed or released (a link elsewhere then opens in the default
            // browser).
            WindowEvent::MouseInput { .. } => {
                let at = self.now();
                self.state.lock().gesture_at = Some(at);
            }
            // The host cancelled it (`block_downloads`).
            WindowEvent::DownloadRequested { url } => self.open_outside(url, "download"),
            _ => {}
        }
    }

    /// Keys the page has (once clicked): Escape goes back or closes, Alt+Left / Alt+Right go back / forward. `true`
    /// keeps the key from the page.
    fn page_key(&self, input: &InputEvent, generation: u64) -> bool {
        if input.kind != InputKind::KeyDown {
            return false;
        }
        let Some(page) = self.live(generation) else {
            return false;
        };
        let at = self.now();
        self.state.lock().gesture_at = Some(at);
        if input.key == "Escape" {
            self.back_or_close();
            true
        } else if input.alt && input.key == "ArrowLeft" {
            go_back(&page);
            true
        } else if input.alt && input.key == "ArrowRight" {
            go_forward(&page);
            true
        } else {
            false
        }
    }

    /// Hook a new page up. The hooks hold the viewer weakly (the host keeps them, and the viewer keeps the host); the
    /// guards refuse on their own when it is gone.
    fn wire(self: &Arc<Self>, page: &BrowserWindow, generation: u64) -> Unsubscribe {
        // Main-frame navigations only: the guard also hears an iframe's redirects (ads, embeds), which load as in a
        // browser and never reach the default browser.
        let viewer: Weak<Inner> = Arc::downgrade(self);
        let _ = page.on_navigation(move |request: &NavigationRequest| {
            if !request.is_main_frame {
                return false;
            }
            let decision = web_viewer_decision(&request.url);
            if decision == WebViewerDecision::Allow {
                return false;
            }
            if let Some(viewer) = viewer.upgrade() {
                if decision == WebViewerDecision::External && viewer.live(generation).is_some() {
                    viewer.open_outside(&request.url, "navigation");
                } else {
                    viewer.log().warn(format!(
                        "web viewer: navigation to {} blocked",
                        redact_url(&request.url)
                    ));
                }
            }
            true
        });

        // No pop-up windows: a link on an allowed site opens in the viewer itself, any other in the default browser.
        let viewer = Arc::downgrade(self);
        page.set_window_open_handler(move |url: &str| {
            if let Some(viewer) = viewer.upgrade() {
                match viewer.live(generation) {
                    Some(page) if web_viewer_decision(url) == WebViewerDecision::Allow => {
                        viewer.load(&page, url.to_string())
                    }
                    _ => viewer.open_outside(url, "new window"),
                }
            }
            WindowOpenDecision::Deny
        });

        let viewer = Arc::downgrade(self);
        let _ = page.on_input(move |input: &InputEvent| {
            viewer
                .upgrade()
                .is_some_and(|viewer| viewer.page_key(input, generation))
        });

        let viewer = Arc::downgrade(self);
        page.on(move |event: &WindowEvent| {
            if let Some(viewer) = viewer.upgrade() {
                viewer.page_event(event, generation);
            }
        })
    }

    fn open(self: &Arc<Self>, kind: SteamLinkKind, app_id: i64) -> anyhow::Result<WebViewerState> {
        let url = steam_link_url(kind, app_id)?;
        let win = (self.deps.window)()
            .filter(|win| !win.is_destroyed())
            .ok_or_else(|| anyhow::anyhow!("PlayOut has no window"))?;
        let electron = self.deps.electron.clone().unwrap_or_else(host);
        // The page shown now goes without the renderer being told: another replaces it at once.
        let (generation, replaced) = {
            let mut state = self.state.lock();
            state.electron = Some(electron.clone());
            state.opening = true;
            let replaced = state.take_view();
            (state.generation, replaced)
        };
        if let Some(view) = replaced {
            view.discard();
        }

        let page = match create_view(&electron, &win) {
            Ok(page) => page,
            Err(err) => {
                // PORT-NOTE: the TypeScript left the renderer with the replaced page's state here. It is told that
                // nothing is open.
                let stale = {
                    let mut state = self.state.lock();
                    let mine = state.generation == generation;
                    if mine {
                        state.opening = false;
                    }
                    mine && state.current.open
                };
                if stale {
                    self.publish();
                }
                return Err(err);
            }
        };
        let view = View {
            events: self.wire(&page, generation),
            page: page.clone(),
            host: win,
            kind,
            first_url: url.clone(),
            starting: true,
        };
        let overtaken = {
            let mut state = self.state.lock();
            if state.generation == generation {
                state.opening = false;
                state.view = Some(view);
                None
            } else {
                Some(view)
            }
        };
        if let Some(view) = overtaken {
            view.discard();
            return Ok(self.state());
        }
        self.place_view();
        self.apply_visible();
        self.log().info(format!(
            "web viewer: {} of Steam app {app_id}",
            kind.as_str()
        ));
        self.load_first(&page, url, generation);
        Ok(self.publish())
    }

    fn state(&self) -> WebViewerState {
        self.state.lock().current.clone()
    }
}

pub struct WebViewer {
    inner: Arc<Inner>,
}

impl WebViewer {
    /// Show one of a Steam app's links (a link already shown is replaced).
    pub async fn open(&self, kind: SteamLinkKind, app_id: i64) -> anyhow::Result<WebViewerState> {
        self.inner.open(kind, app_id)
    }

    pub fn close(&self) {
        self.inner.close();
    }

    pub async fn action(&self, action: WebViewerAction) {
        let inner = &self.inner;
        let Some(page) = inner.page() else { return };
        match action {
            WebViewerAction::Back => go_back(&page),
            WebViewerAction::Forward => go_forward(&page),
            WebViewerAction::Reload => {
                inner.state.lock().failed = false;
                page.reload();
            }
            WebViewerAction::External => {
                let first_url = inner
                    .state
                    .lock()
                    .view
                    .as_ref()
                    .map(|v| v.first_url.clone());
                let url = page_url(&page, &first_url.unwrap_or_default());
                if !url.is_empty() {
                    inner.open_asked(&url, "open in browser");
                }
            }
            WebViewerAction::OpenLink => {
                let held = inner.state.lock().held.take();
                if let Some(held) = held {
                    inner.open_asked(&held.url, "held link");
                    inner.publish();
                }
            }
            WebViewerAction::DismissLink => {
                let held = inner.state.lock().held.take();
                if held.is_some() {
                    inner.publish();
                }
            }
        }
    }

    /// Scroll the page by `delta_y` CSS pixels (down positive): the controller's D-pad and right stick.
    pub async fn scroll(&self, delta_y: f64) {
        let dy = clamp_scroll(delta_y);
        if dy == 0 {
            return;
        }
        let Some(page) = self.inner.page() else {
            return;
        };
        // A number only (`clamp_scroll`).
        // NOT-PORTED: the isolated world the original ran it in (a web view runs scripts in the page's own world).
        let _ = page
            .execute_javascript(&format!(
                "window.scrollBy({{ top: {dy}, left: 0, behavior: 'smooth' }})"
            ))
            .await;
    }

    /// Where the page sits, in the renderer's CSS pixels (scaled by the renderer's zoom factor here).
    pub fn set_bounds(&self, bounds: WebViewerBounds) {
        self.inner.state.lock().bounds = Some(bounds);
        self.inner.place_view();
    }

    /// Show or hide the page: the renderer hides it while something of PlayOut's sits over the viewer (the Quick
    /// panel, a dialog), since nothing PlayOut draws can cover the native view. Hiding gives PlayOut's window the
    /// keyboard back.
    pub fn set_visible(&self, visible: bool) {
        {
            let mut state = self.inner.state.lock();
            if state.visible == visible {
                return;
            }
            state.visible = visible;
            if state.view.is_none() {
                return;
            }
        }
        self.inner.apply_visible();
        if !visible {
            // The keyboard goes back to PlayOut's window (the hidden page must not keep it).
            self.inner.focus_window();
        }
    }

    pub fn state(&self) -> WebViewerState {
        self.inner.state()
    }
}

pub fn create_web_viewer(deps: WebViewerDeps) -> WebViewer {
    WebViewer {
        inner: Arc::new(Inner {
            deps,
            runtime: Handle::try_current().ok(),
            state: Mutex::new(State {
                electron: None,
                view: None,
                opening: false,
                failed: false,
                bounds: None,
                visible: true,
                current: CLOSED_WEB_VIEWER,
                gesture_at: None,
                outside_at: None,
                held: None,
                generation: 0,
            }),
            turn: ReentrantMutex::new(()),
        }),
    }
}
