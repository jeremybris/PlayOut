use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use indexmap::IndexMap;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::host::{
    host, BrowserWindow, Host, InputKind, Size, WebPreferences, WindowContent, WindowEvent,
    WindowOpenDecision, WindowOptions,
};
use crate::logger::{create_logger, Logger};
use crate::util::app_origin::is_app_url;
use crate::window_park::PARKED_URL;

/// Bring a window to the foreground past Windows' foreground lock; gets the window's HWND (decimal).
pub type ForceForeground =
    Arc<dyn Fn(String) -> BoxFuture<'static, anyhow::Result<bool>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct MainWindowOptions {
    pub start_fullscreen: bool,
    /// Query parameters for the UI (mock=1 selects the in-memory API, screen=<name> the initial screen).
    pub query: IndexMap<String, String>,
    /// Fixed window size (used by --screenshot).
    pub fixed_size: Option<Size>,
    pub on_focus_change: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    /// Bring a window to the foreground past Windows' foreground lock (the native host's focus helper). restore()
    /// uses it when the plain focus did not take: the controller only drives PlayOut while it is the active window.
    pub force_foreground: Option<ForceForeground>,
}

/// `/^https?:/i`.
fn is_http_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http:") || lower.starts_with("https:")
}

/// Run a task that nobody waits for: on the runtime the window was created in, else on the current one, else on a
/// thread of its own (a host may call a listener from its UI thread, where there is no runtime).
fn spawn_detached(runtime: &Option<Handle>, task: impl Future<Output = ()> + Send + 'static) {
    let task = crate::main_process::log_panic(create_logger("window"), task);
    match runtime.clone().or_else(|| Handle::try_current().ok()) {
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

/// The main window.
#[derive(Clone)]
pub struct MainWindowHandle {
    win: BrowserWindow,
    host: Arc<dyn Host>,
    query: IndexMap<String, String>,
    force_foreground: Option<ForceForeground>,
    loaded: Arc<watch::Sender<bool>>,
    runtime: Option<Handle>,
    log: Logger,
}

impl MainWindowHandle {
    fn alive(&self) -> Option<&BrowserWindow> {
        if self.win.is_destroyed() {
            None
        } else {
            Some(&self.win)
        }
    }

    /// Load the app page with `all` as its query. Fails when the load failed or was replaced.
    ///
    /// PORT-NOTE: the TS loaded the dev server's URL (`ELECTRON_RENDERER_URL`) in development and the built
    /// index.html otherwise. There is no dev server: the UI is part of the program, and the host shows it for
    /// `WindowContent::App`.
    async fn load_app(&self, all: IndexMap<String, String>) -> anyhow::Result<()> {
        self.win.load(WindowContent::App { query: all }).await?;
        Ok(())
    }

    pub fn get(&self) -> Option<BrowserWindow> {
        self.alive().cloned()
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        if let Some(w) = self.alive() {
            w.set_fullscreen(fullscreen);
        }
    }

    pub fn is_fullscreen(&self) -> bool {
        self.alive().is_some_and(BrowserWindow::is_fullscreen)
    }

    pub fn minimize(&self) {
        if let Some(w) = self.alive() {
            w.minimize();
        }
    }

    pub fn restore(&self) {
        let Some(w) = self.alive() else { return };
        if w.is_minimized() {
            w.restore();
        }
        w.show();
        w.focus();
        // Briefly force on top so Windows actually brings us in front of the game that just exited.
        w.set_always_on_top(true, None);
        let later = self.win.clone();
        spawn_detached(&self.runtime, async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            if !later.is_destroyed() {
                later.set_always_on_top(false, None);
            }
        });
        if !w.is_focused() {
            if let Some(force_foreground) = &self.force_foreground {
                match w.native_handle() {
                    Some(hwnd) => {
                        let taking = force_foreground(hwnd);
                        let log = self.log.clone();
                        spawn_detached(&self.runtime, async move {
                            if let Err(err) = taking.await {
                                log.warn_with("could not take the foreground", format!("{err:#}"));
                            }
                        });
                    }
                    None => self.log.warn_with(
                        "could not take the foreground",
                        "the window has no native handle",
                    ),
                }
            }
        }
    }

    pub fn focus(&self) {
        let Some(w) = self.alive() else { return };
        if w.is_minimized() {
            w.restore();
        }
        w.focus();
    }

    pub fn is_minimized(&self) -> bool {
        self.alive().is_some_and(BrowserWindow::is_minimized)
    }

    /// Has the keyboard focus (PlayOut is the foreground window).
    pub fn is_focused(&self) -> bool {
        self.alive().is_some_and(BrowserWindow::is_focused)
    }

    /// Shown (also when minimized); false when closed to the tray.
    pub fn is_visible(&self) -> bool {
        self.alive().is_some_and(BrowserWindow::is_visible)
    }

    /// Resolves once the UI finished loading (the first time).
    pub async fn when_loaded(&self) {
        let mut loaded = self.loaded.subscribe();
        let _ = loaded.wait_for(|done| *done).await;
    }

    /// Unload the app page for a tiny dark page (window_park.rs): the page's memory is freed, the window stays.
    /// Resolves when that page loaded; fails when the load failed or a newer one replaced it.
    pub async fn park(&self) -> anyhow::Result<()> {
        let Some(w) = self.alive() else {
            return Ok(());
        };
        w.load_url(&PARKED_URL).await?;
        Ok(())
    }

    /// Load the app again after park(), marked as a return (resume=1). Fails like park().
    pub async fn unpark(&self) -> anyhow::Result<()> {
        if self.alive().is_none() {
            return Ok(());
        }
        // The start screen preset (?screen=, screenshot runs) is not opened again on a return.
        let mut query: IndexMap<String, String> = self
            .query
            .iter()
            .filter(|(k, _)| k.as_str() != "screen")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        query.insert("resume".to_string(), "1".to_string());
        self.load_app(query).await
    }

    /// Let the web view throttle the page and drop its tiles while it is out of sight (true), or not (false, the
    /// default).
    pub fn set_background_throttling(&self, throttle: bool) {
        if let Some(w) = self.alive() {
            w.set_background_throttling(throttle);
        }
    }
}

/// PORT-NOTE: returns a `Result` (the host may have no window system); the TS constructor threw.
pub fn create_main_window(options: MainWindowOptions) -> anyhow::Result<MainWindowHandle> {
    let log = create_logger("window");
    let host: Arc<dyn Host> = host();
    let runtime = Handle::try_current().ok();
    let work = host.primary_display().work_area_size();
    let width = options
        .fixed_size
        .map(|s| s.width)
        .unwrap_or_else(|| 1600.min(work.width));
    let height = options
        .fixed_size
        .map(|s| s.height)
        .unwrap_or_else(|| 900.min(work.height));

    // The preload script, the sandbox and the context isolation of the original have no counterpart: a web view has
    // no Node, and only the app's own content reaches the API (host.rs).
    let win = BrowserWindow::create(
        &host,
        WindowOptions {
            label: "main".to_string(),
            width: Some(width),
            height: Some(height),
            min_width: Some(960),
            min_height: Some(540),
            use_content_size: options.fixed_size.is_some(),
            show: false,
            frame: false,
            fullscreen: options.start_fullscreen && options.fixed_size.is_none(),
            background_color: Some("#1f1f1f".to_string()),
            auto_hide_menu_bar: true,
            title: "PlayOut".to_string(),
            web_preferences: WebPreferences {
                spellcheck: false,
                background_throttling: false,
                ..WebPreferences::default()
            },
            ..WindowOptions::default()
        },
    )?;

    let (loaded, _) = watch::channel(false);
    let loaded = Arc::new(loaded);

    {
        let loaded = loaded.clone();
        let shown = AtomicBool::new(false);
        let window = win.clone();
        let on_focus_change = options.on_focus_change.clone();
        let _ = win.on(move |event| match event {
            WindowEvent::DidFinishLoad => {
                loaded.send_replace(true);
            }
            // Shown for the first load only. A park reloads the page (window_park.rs) and 'ready-to-show' may come
            // again for a later load while the window is not visible (minimised or in the tray): showing it then
            // would pop PlayOut up over the running game or out of the tray.
            WindowEvent::ReadyToShow => {
                if !shown.swap(true, Ordering::SeqCst) && !window.is_destroyed() {
                    window.show();
                }
            }
            WindowEvent::Focus => {
                if let Some(on_focus_change) = &on_focus_change {
                    on_focus_change(true);
                }
            }
            WindowEvent::Blur => {
                if let Some(on_focus_change) = &on_focus_change {
                    on_focus_change(false);
                }
            }
            _ => {}
        });
    }

    {
        let host = host.clone();
        let runtime = runtime.clone();
        win.set_window_open_handler(move |url| {
            if is_http_url(url) {
                let (host, url) = (host.clone(), url.to_string());
                spawn_detached(&runtime, async move {
                    let _ = host.open_external(&url).await;
                });
            }
            WindowOpenDecision::Deny
        });
    }

    // The document never navigates away from the app entry (a dropped link or HTML file must not replace the UI).
    // One guard for 'will-navigate' and 'will-redirect'.
    {
        let host = host.clone();
        let runtime = runtime.clone();
        let log = log.clone();
        let _ = win.on_navigation(move |request| {
            let url = request.url.as_str();
            if is_app_url(Some(url), None) {
                return false;
            }
            log.warn(format!("blocked navigation to {url}"));
            if is_http_url(url) {
                let (host, url) = (host.clone(), url.to_string());
                spawn_detached(&runtime, async move {
                    let _ = host.open_external(&url).await;
                });
            }
            true
        });
    }

    // F11 toggles fullscreen regardless of what the UI does; Alt+F4 still closes.
    {
        let window = win.clone();
        let _ = win.on_input(move |input| {
            if input.kind == InputKind::KeyDown && input.key == "F11" {
                window.set_fullscreen(!window.is_fullscreen());
                return true;
            }
            false
        });
    }

    let handle = MainWindowHandle {
        win,
        host,
        query: options.query.clone(),
        force_foreground: options.force_foreground.clone(),
        loaded,
        runtime: runtime.clone(),
        log: log.clone(),
    };

    // A first load cut short (the window hidden to the tray at once, then parked) is not an error: only logged.
    {
        let first = handle.clone();
        let query = options.query.clone();
        let log = log.clone();
        spawn_detached(&runtime, async move {
            if let Err(err) = first.load_app(query).await {
                log.warn_with("the first page load did not finish", format!("{err:#}"));
            }
        });
    }

    log.info(format!(
        "window created {width}x{height} fullscreen={}",
        options.start_fullscreen
    ));

    Ok(handle)
}
