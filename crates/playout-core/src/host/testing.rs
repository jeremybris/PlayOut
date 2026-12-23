//! A host for unit tests: [`FakeHost`] keeps windows, trays, the clipboard and the rest in memory, records what was
//! asked of it, and puts every folder under a temporary folder of its own (removed when the fake is dropped), so a
//! test never reads or writes the user's real data, opens a browser, or ends the test process.
//!
//! ```ignore
//! let host = FakeHost::new();
//! let _guard = host.install();              // host() is this fake on this thread from here on
//! let win = BrowserWindow::create(&host.as_host(), WindowOptions { label: "main".into(), show: false, ..Default::default() })?;
//! win.show();
//! assert!(host.window(win.id()).unwrap().visible);
//! assert_eq!(host.calls(), ["create_window main", "show main"]);
//! assert!(host.navigate(win.id(), "https://example.com/"));   // what a page navigating itself does: guards are asked
//! ```

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::PlayOutEvent;
use serde_json::Value;

use super::{
    override_host, AlwaysOnTopLevel, AppHost, Bitmap, Bounds, CookieInfo, Display, Host, HostEvent,
    HostOverride, HostState, IdleState, InputEvent, InputKind, LoadError, LoginItemSettings,
    MouseInputKind, NavigationRequest, OpenDialogOptions, OpenDialogReturnValue, PaintFrame,
    PathName, ProcessMetric, RequestDetails, ShellHost, Size, TrayId, TrayMenuItem, TrayOptions,
    WebContentsInfo, WindowContent, WindowEvent, WindowHost, WindowId, WindowKind,
    WindowOpenDecision, WindowOptions,
};

/// A folder under the system's temporary folder, removed with everything in it when dropped (`tempfile::TempDir`
/// without the dependency, so this module is there for every crate's tests).
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let name = format!(
            "playout-{prefix}-{}-{}-{:08x}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed),
            rand::random::<u32>()
        );
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::create_dir_all(&path);
        // The form the system itself reports (no 8.3 names, links followed), so paths compare equal in tests.
        let path = std::fs::canonicalize(&path)
            .map(strip_verbatim)
            .unwrap_or(path);
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// `\\?\C:\x` → `C:\x` (what `canonicalize` adds on Windows; the rest of PlayOut compares plain paths).
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

/// A window of the [`FakeHost`], as it is now.
#[derive(Debug, Clone, PartialEq)]
pub struct FakeWindow {
    pub id: WindowId,
    pub options: WindowOptions,
    /// What was last loaded with success.
    pub content: Option<WindowContent>,
    pub url: String,
    pub title: String,
    pub visible: bool,
    pub minimized: bool,
    pub focused: bool,
    pub fullscreen: bool,
    pub always_on_top: bool,
    pub always_on_top_level: Option<AlwaysOnTopLevel>,
    pub bounds: Bounds,
    pub content_size: Size,
    pub focusable: bool,
    pub skip_taskbar: bool,
    pub background_color: Option<String>,
    pub background_throttling: bool,
    pub destroyed: bool,
    /// The addresses shown, oldest first; `history_index` is the one showing.
    pub history: Vec<String>,
    pub history_index: usize,
    /// How many loads and reloads were started.
    pub loads: u32,
    pub painting: bool,
    pub frame_rate: u32,
    pub devtools_open: bool,
    /// The events sent to the UI in this window.
    pub sent: Vec<PlayOutEvent>,
    /// The scripts run in its page.
    pub scripts: Vec<String>,
    ready_shown: bool,
}

impl FakeWindow {
    fn new(id: WindowId, options: WindowOptions) -> Self {
        let bounds = Bounds::new(
            options.x.unwrap_or(0),
            options.y.unwrap_or(0),
            options.width.unwrap_or(800),
            options.height.unwrap_or(600),
        );
        Self {
            id,
            content: None,
            url: String::new(),
            title: options.title.clone(),
            visible: options.show,
            minimized: false,
            focused: false,
            fullscreen: options.fullscreen,
            always_on_top: options.always_on_top,
            always_on_top_level: None,
            bounds,
            content_size: bounds.size(),
            focusable: options.focusable,
            skip_taskbar: options.skip_taskbar,
            background_color: options.background_color.clone(),
            background_throttling: options.web_preferences.background_throttling,
            destroyed: false,
            history: Vec::new(),
            history_index: 0,
            loads: 0,
            painting: false,
            frame_rate: 60,
            devtools_open: false,
            sent: Vec::new(),
            scripts: Vec::new(),
            ready_shown: false,
            options,
        }
    }

    /// The name calls are recorded under: the options' label, else `window#<id>`.
    pub fn label(&self) -> String {
        if self.options.label.is_empty() {
            self.id.to_string()
        } else {
            self.options.label.clone()
        }
    }
}

type ScriptHandler = Arc<dyn Fn(WindowId, &str) -> anyhow::Result<Value> + Send + Sync>;

struct FakeInner {
    calls: Vec<String>,
    failing: HashSet<String>,
    windows: IndexMap<WindowId, FakeWindow>,
    displays: Vec<Display>,
    clipboard: String,
    online: bool,
    packaged: bool,
    ready: bool,
    version: String,
    app_path: PathBuf,
    command_line: Vec<String>,
    languages: Vec<String>,
    idle_state: IdleState,
    idle_time: u32,
    metrics: Vec<ProcessMetric>,
    zoom_factor: f64,
    single_instance: bool,
    login_item: Option<LoginItemSettings>,
    open_dialog_answers: VecDeque<OpenDialogReturnValue>,
    open_dialogs: Vec<(Option<WindowId>, OpenDialogOptions)>,
    load_failures: VecDeque<LoadError>,
    script_handler: Option<ScriptHandler>,
    capture: Option<Bitmap>,
    cookies: HashMap<String, Vec<CookieInfo>>,
    trays: IndexMap<TrayId, TrayOptions>,
    quit: bool,
    exit_code: Option<i32>,
    trashed: u64,
}

/// The recording fake. Make one with [`FakeHost::new`]; it is an `Arc` because hosts are shared.
pub struct FakeHost {
    state: HostState,
    dir: TempDir,
    inner: Mutex<FakeInner>,
}

impl FakeHost {
    /// A fake with its own temporary folders, one 1920x1080 display, online, packaged, version of the workspace.
    pub fn new() -> Arc<Self> {
        let dir = TempDir::new("host");
        let _ = std::fs::create_dir_all(dir.path().join("userData"));
        let app_path = dir.path().join("app");
        Arc::new(Self {
            state: HostState::new(),
            dir,
            inner: Mutex::new(FakeInner {
                calls: Vec::new(),
                failing: HashSet::new(),
                windows: IndexMap::new(),
                displays: vec![Display::headless()],
                clipboard: String::new(),
                online: true,
                packaged: true,
                ready: true,
                version: env!("CARGO_PKG_VERSION").to_string(),
                app_path,
                command_line: Vec::new(),
                languages: vec!["en-US".to_string()],
                idle_state: IdleState::Active,
                idle_time: 0,
                metrics: Vec::new(),
                zoom_factor: 1.0,
                single_instance: true,
                login_item: None,
                open_dialog_answers: VecDeque::new(),
                open_dialogs: Vec::new(),
                load_failures: VecDeque::new(),
                script_handler: None,
                capture: None,
                cookies: HashMap::new(),
                trays: IndexMap::new(),
                quit: false,
                exit_code: None,
                trashed: 0,
            }),
        })
    }

    /// This fake as the `Arc<dyn Host>` the backend takes.
    pub fn as_host(self: &Arc<Self>) -> Arc<dyn Host> {
        self.clone()
    }

    /// Make [`super::host()`] return this fake on the current thread until the guard is dropped.
    pub fn install(self: &Arc<Self>) -> HostOverride {
        override_host(self.clone())
    }

    /// The fake's temporary folder (`userData`, `home`, `app` ... are inside it).
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    // --- what was asked ------------------------------------------------------

    fn record(&self, call: impl Into<String>) {
        self.inner.lock().calls.push(call.into());
    }

    /// Every recorded call, oldest first: the method name, then what it was about (`show main`,
    /// `open_external https://...`, `trash_item C:\...`).
    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().calls.clone()
    }

    /// The recorded calls, which are forgotten.
    pub fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.lock().calls)
    }

    /// The recorded calls of one method (`calls_of("open_external")`), without the method name.
    pub fn calls_of(&self, method: &str) -> Vec<String> {
        self.inner
            .lock()
            .calls
            .iter()
            .filter_map(|call| {
                let rest = call.strip_prefix(method)?;
                if rest.is_empty() {
                    Some(String::new())
                } else {
                    rest.strip_prefix(' ').map(str::to_string)
                }
            })
            .collect()
    }

    /// Make a method fail from now on: `open_external`, `open_path`, `trash_item`, `create_window`, `create_tray`,
    /// `execute_javascript`, `capture_page`, `clear_partition`, `set_login_item_settings`.
    pub fn fail(&self, method: &str) {
        self.inner.lock().failing.insert(method.to_string());
    }

    /// Undo [`FakeHost::fail`].
    pub fn succeed(&self, method: &str) {
        self.inner.lock().failing.remove(method);
    }

    fn check(&self, method: &str) -> anyhow::Result<()> {
        if self.inner.lock().failing.contains(method) {
            anyhow::bail!("{method} failed (FakeHost)");
        }
        Ok(())
    }

    // --- set-up --------------------------------------------------------------

    pub fn set_packaged(&self, packaged: bool) {
        self.inner.lock().packaged = packaged;
    }

    pub fn set_ready(&self, ready: bool) {
        self.inner.lock().ready = ready;
    }

    pub fn set_version(&self, version: &str) {
        self.inner.lock().version = version.to_string();
    }

    /// Where `app_path()` points (default: an empty `app` folder of the fake). A test that reads the real
    /// `resources/` points it at the workspace.
    pub fn set_app_path(&self, path: &Path) {
        self.inner.lock().app_path = path.to_path_buf();
    }

    pub fn set_command_line(&self, args: &[&str]) {
        self.inner.lock().command_line = args.iter().map(|arg| arg.to_string()).collect();
    }

    pub fn set_languages(&self, languages: &[&str]) {
        self.inner.lock().languages = languages.iter().map(|l| l.to_string()).collect();
    }

    pub fn set_online(&self, online: bool) {
        self.inner.lock().online = online;
    }

    pub fn set_idle(&self, state: IdleState, idle_time_secs: u32) {
        let mut inner = self.inner.lock();
        inner.idle_state = state;
        inner.idle_time = idle_time_secs;
    }

    pub fn set_metrics(&self, metrics: Vec<ProcessMetric>) {
        self.inner.lock().metrics = metrics;
    }

    pub fn set_displays(&self, displays: Vec<Display>) {
        self.inner.lock().displays = displays;
    }

    pub fn set_clipboard(&self, text: &str) {
        self.inner.lock().clipboard = text.to_string();
    }

    pub fn clipboard(&self) -> String {
        self.inner.lock().clipboard.clone()
    }

    pub fn set_zoom_factor(&self, zoom: f64) {
        self.inner.lock().zoom_factor = zoom;
    }

    /// What `request_single_instance_lock()` answers (default `true`).
    pub fn set_single_instance(&self, granted: bool) {
        self.inner.lock().single_instance = granted;
    }

    /// The answer of the next file dialog (answers are used in the order given; with none left a dialog is
    /// canceled).
    pub fn answer_open_dialog(&self, paths: &[&Path]) {
        self.inner
            .lock()
            .open_dialog_answers
            .push_back(OpenDialogReturnValue {
                canceled: paths.is_empty(),
                file_paths: paths.iter().map(|p| p.to_path_buf()).collect(),
            });
    }

    /// The file dialogs shown so far: their owner and options.
    pub fn open_dialogs(&self) -> Vec<(Option<WindowId>, OpenDialogOptions)> {
        self.inner.lock().open_dialogs.clone()
    }

    /// The next load fails with `error` (failures are used in the order given).
    pub fn fail_next_load(&self, error: LoadError) {
        self.inner.lock().load_failures.push_back(error);
    }

    /// What `execute_javascript` answers (default: `null`).
    pub fn on_script(
        &self,
        handler: impl Fn(WindowId, &str) -> anyhow::Result<Value> + Send + Sync + 'static,
    ) {
        self.inner.lock().script_handler = Some(Arc::new(handler));
    }

    /// What `capture_page` answers (default: a transparent picture of the page's size).
    pub fn set_capture(&self, bitmap: Bitmap) {
        self.inner.lock().capture = Some(bitmap);
    }

    pub fn set_cookies(&self, partition: &str, cookies: Vec<CookieInfo>) {
        self.inner
            .lock()
            .cookies
            .insert(partition.to_string(), cookies);
    }

    pub fn set_devtools_open(&self, window: WindowId, open: bool) {
        self.update(window, |w| w.devtools_open = open);
    }

    // --- state ---------------------------------------------------------------

    /// A window as it is now (also after it was destroyed); `None` for an id this fake never made.
    pub fn window(&self, window: WindowId) -> Option<FakeWindow> {
        self.inner.lock().windows.get(&window).cloned()
    }

    /// Every window ever made, oldest first.
    pub fn windows(&self) -> Vec<FakeWindow> {
        self.inner.lock().windows.values().cloned().collect()
    }

    /// The newest window with that label that still exists.
    pub fn window_by_label(&self, label: &str) -> Option<FakeWindow> {
        self.inner
            .lock()
            .windows
            .values()
            .rev()
            .find(|w| !w.destroyed && w.options.label == label)
            .cloned()
    }

    /// The tray icons that exist.
    pub fn trays(&self) -> Vec<(TrayId, TrayOptions)> {
        self.inner
            .lock()
            .trays
            .iter()
            .map(|(id, options)| (*id, options.clone()))
            .collect()
    }

    /// Whether `quit()` went through (no guard held it back).
    pub fn has_quit(&self) -> bool {
        self.inner.lock().quit
    }

    /// The code `exit()` was called with.
    pub fn exit_code(&self) -> Option<i32> {
        self.inner.lock().exit_code
    }

    /// The login item last written, if it is on.
    pub fn login_item(&self) -> Option<LoginItemSettings> {
        self.inner.lock().login_item.clone()
    }

    fn label(&self, window: WindowId) -> String {
        self.inner
            .lock()
            .windows
            .get(&window)
            .map(FakeWindow::label)
            .unwrap_or_else(|| window.to_string())
    }

    /// Change a window that still exists.
    fn update<R>(&self, window: WindowId, f: impl FnOnce(&mut FakeWindow) -> R) -> Option<R> {
        let mut inner = self.inner.lock();
        let w = inner.windows.get_mut(&window)?;
        if w.destroyed {
            return None;
        }
        Some(f(w))
    }

    fn read<R>(&self, window: WindowId, f: impl FnOnce(&FakeWindow) -> R) -> Option<R> {
        let inner = self.inner.lock();
        let w = inner.windows.get(&window)?;
        if w.destroyed {
            return None;
        }
        Some(f(w))
    }

    fn emit_all(&self, window: WindowId, events: Vec<WindowEvent>) {
        for event in events {
            self.state.emit_window(window, event);
        }
    }

    // --- playing the user, the page and the system --------------------------

    /// Tell the listeners something happened (`HostEvent::Suspend`, a second instance, ...).
    pub fn emit(&self, event: HostEvent) {
        self.state.emit(event);
    }

    /// Tell the listeners something happened to a window, without changing the fake's window.
    pub fn emit_window(&self, window: WindowId, event: WindowEvent) {
        self.state.emit_window(window, event);
    }

    /// The page navigates itself (a link, `location.href = ...`): the navigation guards are asked. `true`: it went
    /// through, and the page is at `url` now.
    pub fn navigate(&self, window: WindowId, url: &str) -> bool {
        self.page_navigation(window, url, false)
    }

    /// A server redirect during a navigation (`will-redirect`). `true`: it went through.
    pub fn redirect(&self, window: WindowId, url: &str) -> bool {
        self.page_navigation(window, url, true)
    }

    fn page_navigation(&self, window: WindowId, url: &str, is_redirect: bool) -> bool {
        if self.is_destroyed(window) {
            return false;
        }
        let allowed = self.state.navigation_requested(
            window,
            &NavigationRequest {
                url: url.to_string(),
                is_main_frame: true,
                is_redirect,
            },
        );
        if !allowed {
            return false;
        }
        self.commit(window, WindowContent::Url(url.to_string()), url);
        self.emit_all(
            window,
            vec![
                WindowEvent::DidNavigate {
                    url: url.to_string(),
                },
                WindowEvent::DidFinishLoad,
            ],
        );
        true
    }

    fn commit(&self, window: WindowId, content: WindowContent, url: &str) {
        self.update(window, |w| {
            w.content = Some(content);
            w.url = url.to_string();
            if !w.history.is_empty() {
                w.history.truncate(w.history_index + 1);
            }
            w.history.push(url.to_string());
            w.history_index = w.history.len() - 1;
        });
    }

    /// The page asks for a new window (`window.open`, a `target=_blank` link): the window-open handler is asked.
    /// `Some`: it was allowed, and this is the child window the fake made for it.
    pub fn open_window(&self, window: WindowId, url: &str) -> Option<WindowId> {
        if self.is_destroyed(window) {
            return None;
        }
        if self.state.window_open_requested(window, url) != WindowOpenDecision::Allow {
            return None;
        }
        let parent = self.window(window)?;
        let mut options = WindowOptions {
            label: format!("{}:popup", parent.label()),
            parent: Some(window),
            auto_hide_menu_bar: true,
            ..WindowOptions::default()
        };
        options.web_preferences.partition = parent.options.web_preferences.partition.clone();
        let child = self.create_window(options).ok()?;
        self.commit(child, WindowContent::Url(url.to_string()), url);
        self.state
            .emit_window(window, WindowEvent::ChildWindowCreated { child });
        Some(child)
    }

    /// A key is pressed in the page. `true`: a guard kept it from the page.
    pub fn press_key(&self, window: WindowId, key: &str) -> bool {
        self.send_input(
            window,
            InputEvent {
                kind: InputKind::KeyDown,
                key: key.to_string(),
                alt: false,
                control: false,
                shift: false,
                meta: false,
            },
        )
    }

    /// A key event reaches the page. `true`: a guard kept it from the page.
    pub fn send_input(&self, window: WindowId, input: InputEvent) -> bool {
        if self.is_destroyed(window) {
            return false;
        }
        self.state.input_received(window, &input)
    }

    /// The user clicks in the page.
    pub fn click(&self, window: WindowId) {
        self.emit_all(
            window,
            vec![
                WindowEvent::MouseInput {
                    kind: MouseInputKind::MouseDown,
                },
                WindowEvent::MouseInput {
                    kind: MouseInputKind::MouseUp,
                },
            ],
        );
    }

    /// The page makes a request its `request_filter` matches.
    pub fn request(&self, window: WindowId, details: RequestDetails) {
        self.state
            .emit_window(window, WindowEvent::Request(details));
    }

    /// The page changes its title (kept from the window when the options lock the title).
    pub fn set_page_title(&self, window: WindowId, title: &str) {
        self.update(window, |w| {
            if !w.options.lock_title {
                w.title = title.to_string();
            }
        });
        self.state.emit_window(
            window,
            WindowEvent::PageTitleUpdated {
                title: title.to_string(),
            },
        );
    }

    /// The page's process dies.
    pub fn crash(&self, window: WindowId, reason: &str) {
        self.state.emit_window(
            window,
            WindowEvent::RenderProcessGone {
                reason: reason.to_string(),
            },
        );
    }

    /// An offscreen page hands out a frame (only while it is painting).
    pub fn paint(&self, window: WindowId, frame: PaintFrame) {
        if self.read(window, |w| w.painting).unwrap_or(false) {
            self.state.emit_window(window, WindowEvent::Paint(frame));
        }
    }

    /// The user clicks the tray icon.
    pub fn tray_click(&self, tray: TrayId) {
        self.state.emit(HostEvent::TrayClick { tray });
    }

    /// The user chooses an item of the tray icon's menu.
    pub fn tray_menu_click(&self, tray: TrayId, id: &str) {
        self.state.emit(HostEvent::TrayMenuClick {
            tray,
            id: id.to_string(),
        });
    }

    fn fake_path(&self, name: PathName) -> PathBuf {
        let root = self.dir.path();
        let home = root.join("home");
        match name {
            PathName::Home => home,
            PathName::AppData => root.join("appData"),
            PathName::UserData => root.join("userData"),
            PathName::Temp => root.join("temp"),
            PathName::Exe => self.inner.lock().app_path.join(if cfg!(windows) {
                "PlayOut.exe"
            } else {
                "playout"
            }),
            PathName::Desktop => home.join("Desktop"),
            PathName::Documents => home.join("Documents"),
            PathName::Downloads => home.join("Downloads"),
            PathName::Music => home.join("Music"),
            PathName::Pictures => home.join("Pictures"),
            PathName::Videos => home.join("Videos"),
            PathName::Logs => root.join("userData").join("logs"),
        }
    }
}

#[async_trait]
impl AppHost for FakeHost {
    fn state(&self) -> &HostState {
        &self.state
    }

    fn version(&self) -> String {
        self.inner.lock().version.clone()
    }

    fn is_packaged(&self) -> bool {
        self.inner.lock().packaged
    }

    fn is_ready(&self) -> bool {
        self.inner.lock().ready
    }

    fn path(&self, name: PathName) -> PathBuf {
        if let Some(path) = self.state.path_override(name) {
            return path;
        }
        if name == PathName::Logs {
            return self.path(PathName::UserData).join("logs");
        }
        self.fake_path(name)
    }

    fn app_path(&self) -> PathBuf {
        self.inner.lock().app_path.clone()
    }

    fn command_line(&self) -> Vec<String> {
        self.inner.lock().command_line.clone()
    }

    fn set_app_user_model_id(&self, id: &str) {
        self.record(format!("set_app_user_model_id {id}"));
        self.state.set_app_user_model_id(id);
    }

    fn request_single_instance_lock(&self) -> bool {
        self.record("request_single_instance_lock");
        self.inner.lock().single_instance
    }

    fn release_single_instance_lock(&self) {
        self.record("release_single_instance_lock");
    }

    /// Asks the guards; when none holds the quit back, closes every window and reports `WillQuit`. The test
    /// process goes on: see [`FakeHost::has_quit`].
    fn quit(&self) {
        self.record("quit");
        if !self.state.before_quit() {
            return;
        }
        let open: Vec<WindowId> = self
            .inner
            .lock()
            .windows
            .values()
            .filter(|w| !w.destroyed)
            .map(|w| w.id)
            .collect();
        self.inner.lock().quit = true;
        for window in open {
            self.destroy_quietly(window);
        }
        self.state.emit(HostEvent::WillQuit);
    }

    /// Recorded only: see [`FakeHost::exit_code`].
    fn exit(&self, code: i32) {
        self.record(format!("exit {code}"));
        self.inner.lock().exit_code = Some(code);
    }

    fn relaunch(&self, args: Option<Vec<String>>) {
        self.record("relaunch");
        self.state
            .set_relaunch(args.unwrap_or_else(|| self.command_line()));
    }

    fn set_login_item_settings(&self, settings: &LoginItemSettings) -> anyhow::Result<()> {
        self.record(format!(
            "set_login_item_settings {}",
            settings.open_at_login
        ));
        self.check("set_login_item_settings")?;
        self.inner.lock().login_item = settings.open_at_login.then(|| settings.clone());
        Ok(())
    }

    fn get_login_item_settings(
        &self,
        options: &LoginItemSettings,
    ) -> anyhow::Result<LoginItemSettings> {
        let open_at_login = self
            .inner
            .lock()
            .login_item
            .as_ref()
            .map(|item| item.path == options.path && item.args == options.args)
            .unwrap_or(false);
        Ok(LoginItemSettings {
            open_at_login,
            path: options.path.clone(),
            args: options.args.clone(),
        })
    }

    fn preferred_system_languages(&self) -> Vec<String> {
        self.inner.lock().languages.clone()
    }

    fn app_metrics(&self) -> Vec<ProcessMetric> {
        self.inner.lock().metrics.clone()
    }

    fn system_idle_state(&self, _idle_threshold_secs: u32) -> IdleState {
        self.inner.lock().idle_state
    }

    fn system_idle_time(&self) -> u32 {
        self.inner.lock().idle_time
    }
}

#[async_trait]
impl ShellHost for FakeHost {
    async fn open_external(&self, url: &str) -> anyhow::Result<()> {
        self.record(format!("open_external {url}"));
        self.check("open_external")
    }

    async fn open_path(&self, path: &Path) -> anyhow::Result<()> {
        self.record(format!("open_path {}", path.display()));
        self.check("open_path")
    }

    fn show_item_in_folder(&self, path: &Path) {
        self.record(format!("show_item_in_folder {}", path.display()));
    }

    /// Recorded; an item inside a temporary folder is also taken away (moved into the fake's own `trash` folder),
    /// as the Recycle Bin would. Anything elsewhere is left where it is.
    async fn trash_item(&self, path: &Path) -> anyhow::Result<()> {
        self.record(format!("trash_item {}", path.display()));
        self.check("trash_item")?;
        let temp = std::fs::canonicalize(std::env::temp_dir())
            .map(strip_verbatim)
            .unwrap_or_else(|_| std::env::temp_dir());
        let inside_temp = path.starts_with(self.dir.path())
            || path.starts_with(&temp)
            || path.starts_with(std::env::temp_dir());
        if inside_temp && std::fs::symlink_metadata(path).is_ok() {
            let trash = self.dir.path().join("trash");
            std::fs::create_dir_all(&trash)?;
            let n = {
                let mut inner = self.inner.lock();
                inner.trashed += 1;
                inner.trashed
            };
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            std::fs::rename(path, trash.join(format!("{n}-{name}")))?;
        }
        Ok(())
    }

    fn clipboard_read_text(&self) -> String {
        self.inner.lock().clipboard.clone()
    }

    fn clipboard_write_text(&self, text: &str) {
        self.record(format!("clipboard_write_text {text}"));
        self.inner.lock().clipboard = text.to_string();
    }

    fn is_online(&self) -> bool {
        self.inner.lock().online
    }

    fn show_error_box(&self, title: &str, content: &str) {
        self.record(format!("show_error_box {title}: {content}"));
    }

    async fn show_open_dialog(
        &self,
        owner: Option<WindowId>,
        options: OpenDialogOptions,
    ) -> anyhow::Result<OpenDialogReturnValue> {
        self.record(format!(
            "show_open_dialog {}",
            options.title.clone().unwrap_or_default()
        ));
        let mut inner = self.inner.lock();
        inner.open_dialogs.push((owner, options));
        Ok(inner
            .open_dialog_answers
            .pop_front()
            .unwrap_or_else(OpenDialogReturnValue::canceled))
    }
}

impl FakeHost {
    /// Destroy a window and everything it owns; reports `Closed` for each, and `WindowAllClosed` when the last
    /// top-level window went.
    fn destroy_quietly(&self, window: WindowId) {
        let (owned, was_alive) = {
            let inner = self.inner.lock();
            let owned: Vec<WindowId> = inner
                .windows
                .values()
                .filter(|w| !w.destroyed && w.options.parent == Some(window))
                .map(|w| w.id)
                .collect();
            let alive = inner
                .windows
                .get(&window)
                .map(|w| !w.destroyed)
                .unwrap_or(false);
            (owned, alive)
        };
        if !was_alive {
            return;
        }
        for child in owned {
            self.destroy_quietly(child);
        }
        let was_top_level = {
            let mut inner = self.inner.lock();
            match inner.windows.get_mut(&window) {
                Some(w) => {
                    w.destroyed = true;
                    w.visible = false;
                    w.focused = false;
                    w.painting = false;
                    w.options.kind == WindowKind::Window
                }
                None => false,
            }
        };
        self.state.emit_window(window, WindowEvent::Closed);
        if was_top_level && self.all_windows().is_empty() {
            self.state.emit(HostEvent::WindowAllClosed);
        }
    }

    /// Take the focus from every other window; the events to report.
    fn focus_window(&self, window: WindowId) -> Vec<(WindowId, WindowEvent)> {
        let mut inner = self.inner.lock();
        let mut events = Vec::new();
        let alive = inner
            .windows
            .get(&window)
            .map(|w| !w.destroyed)
            .unwrap_or(false);
        if !alive {
            return events;
        }
        for w in inner.windows.values_mut() {
            if w.id != window && w.focused {
                w.focused = false;
                events.push((w.id, WindowEvent::Blur));
            }
        }
        if let Some(w) = inner.windows.get_mut(&window) {
            if !w.focused {
                w.focused = true;
                events.push((window, WindowEvent::Focus));
            }
        }
        events
    }
}

#[async_trait]
impl WindowHost for FakeHost {
    fn displays(&self) -> Vec<Display> {
        self.inner.lock().displays.clone()
    }

    fn create_window(&self, options: WindowOptions) -> anyhow::Result<WindowId> {
        let id = WindowId::next();
        let window = FakeWindow::new(id, options);
        self.record(format!("create_window {}", window.label()));
        self.check("create_window")?;
        self.inner.lock().windows.insert(id, window);
        self.state.emit(HostEvent::WindowCreated { window: id });
        Ok(id)
    }

    fn all_windows(&self) -> Vec<WindowId> {
        self.inner
            .lock()
            .windows
            .values()
            .filter(|w| !w.destroyed && w.options.kind == WindowKind::Window)
            .map(|w| w.id)
            .collect()
    }

    fn child_windows(&self, window: WindowId) -> Vec<WindowId> {
        self.inner
            .lock()
            .windows
            .values()
            .filter(|w| {
                !w.destroyed
                    && w.options.kind == WindowKind::Window
                    && w.options.parent == Some(window)
            })
            .map(|w| w.id)
            .collect()
    }

    fn web_contents_info(&self) -> Vec<WebContentsInfo> {
        self.inner
            .lock()
            .windows
            .values()
            .filter(|w| !w.destroyed)
            .map(|w| WebContentsInfo {
                window: w.id,
                pid: 4000 + w.id.0 as u32,
                url: w.url.clone(),
                r#type: w.options.kind.web_contents_type().to_string(),
            })
            .collect()
    }

    fn is_destroyed(&self, window: WindowId) -> bool {
        self.read(window, |_| ()).is_none()
    }

    async fn load(&self, window: WindowId, content: WindowContent) -> Result<(), LoadError> {
        let url = content.url(&self.app_url());
        self.record(format!("load {} {url}", self.label(window)));
        if self.update(window, |w| w.loads += 1).is_none() {
            return Err(LoadError::failed(url));
        }
        self.emit_all(
            window,
            vec![
                WindowEvent::DidStartLoading,
                WindowEvent::DidStartNavigation {
                    url: url.clone(),
                    is_main_frame: true,
                    is_same_document: false,
                },
            ],
        );
        let failure = self.inner.lock().load_failures.pop_front();
        if let Some(error) = failure {
            self.emit_all(
                window,
                vec![
                    WindowEvent::DidFailLoad {
                        error_code: error.code,
                        error_description: error.description.clone(),
                        url: url.clone(),
                        is_main_frame: true,
                    },
                    WindowEvent::DidStopLoading,
                ],
            );
            return Err(error);
        }
        // A window destroyed by a listener of the events above loads nothing.
        if self.is_destroyed(window) {
            return Err(LoadError::aborted(url));
        }
        self.commit(window, content, &url);
        let first = self
            .update(window, |w| !std::mem::replace(&mut w.ready_shown, true))
            .unwrap_or(false);
        let mut events = vec![
            WindowEvent::DidNavigate { url: url.clone() },
            WindowEvent::DidFinishLoad,
            WindowEvent::DidStopLoading,
        ];
        if first {
            events.push(WindowEvent::ReadyToShow);
        }
        self.emit_all(window, events);
        Ok(())
    }

    fn show(&self, window: WindowId) {
        self.record(format!("show {}", self.label(window)));
        let shown = self.update(window, |w| !std::mem::replace(&mut w.visible, true));
        let Some(shown) = shown else { return };
        if shown {
            self.state.emit_window(window, WindowEvent::Show);
        }
        let focusable = self
            .read(window, |w| {
                w.focusable && w.options.kind == WindowKind::Window
            })
            .unwrap_or(false);
        if focusable {
            for (id, event) in self.focus_window(window) {
                self.state.emit_window(id, event);
            }
        }
    }

    fn show_inactive(&self, window: WindowId) {
        self.record(format!("show_inactive {}", self.label(window)));
        if self.update(window, |w| !std::mem::replace(&mut w.visible, true)) == Some(true) {
            self.state.emit_window(window, WindowEvent::Show);
        }
    }

    fn hide(&self, window: WindowId) {
        self.record(format!("hide {}", self.label(window)));
        let changed = self.update(window, |w| {
            (
                std::mem::replace(&mut w.visible, false),
                std::mem::replace(&mut w.focused, false),
            )
        });
        let Some((was_visible, was_focused)) = changed else {
            return;
        };
        if was_visible {
            self.state.emit_window(window, WindowEvent::Hide);
        }
        if was_focused {
            self.state.emit_window(window, WindowEvent::Blur);
        }
    }

    fn close(&self, window: WindowId) {
        self.record(format!("close {}", self.label(window)));
        if self.is_destroyed(window) {
            return;
        }
        if self.state.close_requested(window) {
            self.destroy_quietly(window);
        }
    }

    fn destroy(&self, window: WindowId) {
        self.record(format!("destroy {}", self.label(window)));
        self.destroy_quietly(window);
    }

    fn focus(&self, window: WindowId) {
        self.record(format!("focus {}", self.label(window)));
        for (id, event) in self.focus_window(window) {
            self.state.emit_window(id, event);
        }
    }

    fn focus_page(&self, window: WindowId) {
        self.record(format!("focus_page {}", self.label(window)));
    }

    fn minimize(&self, window: WindowId) {
        self.record(format!("minimize {}", self.label(window)));
        let changed = self.update(window, |w| {
            (
                !std::mem::replace(&mut w.minimized, true),
                std::mem::replace(&mut w.focused, false),
            )
        });
        let Some((minimized, was_focused)) = changed else {
            return;
        };
        if minimized {
            self.state.emit_window(window, WindowEvent::Minimize);
        }
        if was_focused {
            self.state.emit_window(window, WindowEvent::Blur);
        }
    }

    fn restore(&self, window: WindowId) {
        self.record(format!("restore {}", self.label(window)));
        if self.update(window, |w| std::mem::replace(&mut w.minimized, false)) == Some(true) {
            self.state.emit_window(window, WindowEvent::Restore);
        }
    }

    fn is_visible(&self, window: WindowId) -> bool {
        self.read(window, |w| w.visible).unwrap_or(false)
    }

    fn is_minimized(&self, window: WindowId) -> bool {
        self.read(window, |w| w.minimized).unwrap_or(false)
    }

    fn is_focused(&self, window: WindowId) -> bool {
        self.read(window, |w| w.focused).unwrap_or(false)
    }

    fn is_fullscreen(&self, window: WindowId) -> bool {
        self.read(window, |w| w.fullscreen).unwrap_or(false)
    }

    fn set_fullscreen(&self, window: WindowId, fullscreen: bool) {
        self.record(format!(
            "set_fullscreen {} {fullscreen}",
            self.label(window)
        ));
        let before = self.update(window, |w| std::mem::replace(&mut w.fullscreen, fullscreen));
        if let Some(before) = before {
            if before != fullscreen {
                self.state.emit_window(
                    window,
                    if fullscreen {
                        WindowEvent::EnterFullScreen
                    } else {
                        WindowEvent::LeaveFullScreen
                    },
                );
            }
        }
    }

    fn set_always_on_top(&self, window: WindowId, flag: bool, level: Option<AlwaysOnTopLevel>) {
        self.record(format!("set_always_on_top {} {flag}", self.label(window)));
        self.update(window, |w| {
            w.always_on_top = flag;
            w.always_on_top_level = if flag { level } else { None };
        });
    }

    fn set_bounds(&self, window: WindowId, bounds: Bounds) {
        self.record(format!(
            "set_bounds {} {},{} {}x{}",
            self.label(window),
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height
        ));
        self.update(window, |w| {
            w.bounds = bounds;
            w.content_size = bounds.size();
        });
    }

    fn bounds(&self, window: WindowId) -> Bounds {
        self.read(window, |w| w.bounds).unwrap_or_default()
    }

    fn set_content_size(&self, window: WindowId, width: i32, height: i32) {
        self.record(format!(
            "set_content_size {} {width}x{height}",
            self.label(window)
        ));
        self.update(window, |w| {
            w.content_size = Size { width, height };
            w.bounds.width = width;
            w.bounds.height = height;
        });
    }

    fn content_size(&self, window: WindowId) -> Size {
        self.read(window, |w| w.content_size).unwrap_or_default()
    }

    fn set_focusable(&self, window: WindowId, focusable: bool) {
        self.record(format!("set_focusable {} {focusable}", self.label(window)));
        self.update(window, |w| w.focusable = focusable);
    }

    fn set_skip_taskbar(&self, window: WindowId, skip: bool) {
        self.record(format!("set_skip_taskbar {} {skip}", self.label(window)));
        self.update(window, |w| w.skip_taskbar = skip);
    }

    fn set_background_color(&self, window: WindowId, color: &str) {
        self.update(window, |w| w.background_color = Some(color.to_string()));
    }

    /// A made-up handle (`100000 + id`) for a top-level window.
    fn native_handle(&self, window: WindowId) -> Option<String> {
        self.read(window, |w| w.options.kind == WindowKind::Window)
            .filter(|top_level| *top_level)
            .map(|_| (100_000 + window.0).to_string())
    }

    fn url(&self, window: WindowId) -> String {
        self.read(window, |w| w.url.clone()).unwrap_or_default()
    }

    fn title(&self, window: WindowId) -> String {
        self.read(window, |w| w.title.clone()).unwrap_or_default()
    }

    fn can_go_back(&self, window: WindowId) -> bool {
        self.read(window, |w| w.history_index > 0).unwrap_or(false)
    }

    fn can_go_forward(&self, window: WindowId) -> bool {
        self.read(window, |w| w.history_index + 1 < w.history.len())
            .unwrap_or(false)
    }

    fn go_back(&self, window: WindowId) {
        self.record(format!("go_back {}", self.label(window)));
        let url = self
            .update(window, |w| {
                if w.history_index == 0 {
                    return None;
                }
                w.history_index -= 1;
                w.url = w.history[w.history_index].clone();
                Some(w.url.clone())
            })
            .flatten();
        if let Some(url) = url {
            self.state
                .emit_window(window, WindowEvent::DidNavigate { url });
        }
    }

    fn go_forward(&self, window: WindowId) {
        self.record(format!("go_forward {}", self.label(window)));
        let url = self
            .update(window, |w| {
                if w.history_index + 1 >= w.history.len() {
                    return None;
                }
                w.history_index += 1;
                w.url = w.history[w.history_index].clone();
                Some(w.url.clone())
            })
            .flatten();
        if let Some(url) = url {
            self.state
                .emit_window(window, WindowEvent::DidNavigate { url });
        }
    }

    fn reload(&self, window: WindowId) {
        self.record(format!("reload {}", self.label(window)));
        if self.update(window, |w| w.loads += 1).is_some() {
            self.emit_all(
                window,
                vec![
                    WindowEvent::DidStartLoading,
                    WindowEvent::DidFinishLoad,
                    WindowEvent::DidStopLoading,
                ],
            );
        }
    }

    fn clear_history(&self, window: WindowId) {
        self.record(format!("clear_history {}", self.label(window)));
        self.update(window, |w| {
            w.history = if w.url.is_empty() {
                Vec::new()
            } else {
                vec![w.url.clone()]
            };
            w.history_index = 0;
        });
    }

    fn zoom_factor(&self, _window: WindowId) -> f64 {
        self.inner.lock().zoom_factor
    }

    fn set_background_throttling(&self, window: WindowId, allowed: bool) {
        self.record(format!(
            "set_background_throttling {} {allowed}",
            self.label(window)
        ));
        self.update(window, |w| w.background_throttling = allowed);
    }

    fn is_devtools_open(&self, window: WindowId) -> bool {
        self.read(window, |w| w.devtools_open).unwrap_or(false)
    }

    fn page_process_id(&self, window: WindowId) -> u32 {
        self.read(window, |w| 4000 + w.id.0 as u32).unwrap_or(0)
    }

    async fn execute_javascript(&self, window: WindowId, script: &str) -> anyhow::Result<Value> {
        self.check("execute_javascript")?;
        if self
            .update(window, |w| w.scripts.push(script.to_string()))
            .is_none()
        {
            anyhow::bail!("window closed");
        }
        let handler = self.inner.lock().script_handler.clone();
        match handler {
            Some(handler) => handler(window, script),
            None => Ok(Value::Null),
        }
    }

    async fn capture_page(&self, window: WindowId) -> anyhow::Result<Bitmap> {
        self.record(format!("capture_page {}", self.label(window)));
        self.check("capture_page")?;
        let Some(size) = self.read(window, |w| w.content_size) else {
            anyhow::bail!("window closed");
        };
        if let Some(bitmap) = self.inner.lock().capture.clone() {
            return Ok(bitmap);
        }
        let (width, height) = (size.width.max(0) as u32, size.height.max(0) as u32);
        Ok(Bitmap {
            width,
            height,
            bgra: vec![0; width as usize * height as usize * 4],
        })
    }

    fn set_frame_rate(&self, window: WindowId, fps: u32) {
        self.update(window, |w| w.frame_rate = fps);
    }

    fn start_painting(&self, window: WindowId) {
        self.record(format!("start_painting {}", self.label(window)));
        self.update(window, |w| w.painting = true);
    }

    fn stop_painting(&self, window: WindowId) {
        self.record(format!("stop_painting {}", self.label(window)));
        self.update(window, |w| w.painting = false);
    }

    fn invalidate(&self, window: WindowId) {
        self.record(format!("invalidate {}", self.label(window)));
    }

    fn send_event(&self, window: WindowId, event: &PlayOutEvent) {
        self.update(window, |w| w.sent.push(event.clone()));
    }

    async fn clear_partition(&self, partition: &str) -> anyhow::Result<()> {
        self.record(format!("clear_partition {partition}"));
        self.check("clear_partition")?;
        self.inner.lock().cookies.remove(partition);
        if let Some(dir) = self.partition_data_dir(partition) {
            let _ = std::fs::remove_dir_all(dir);
        }
        Ok(())
    }

    async fn cookies(
        &self,
        partition: &str,
        _url: Option<&str>,
    ) -> anyhow::Result<Vec<CookieInfo>> {
        Ok(self
            .inner
            .lock()
            .cookies
            .get(partition)
            .cloned()
            .unwrap_or_default())
    }

    fn create_tray(&self, options: TrayOptions) -> anyhow::Result<TrayId> {
        self.record("create_tray");
        self.check("create_tray")?;
        let id = TrayId::next();
        self.inner.lock().trays.insert(id, options);
        Ok(id)
    }

    fn set_tray_menu(&self, tray: TrayId, menu: Vec<TrayMenuItem>) {
        self.record("set_tray_menu");
        if let Some(options) = self.inner.lock().trays.get_mut(&tray) {
            options.menu = menu;
        }
    }

    fn destroy_tray(&self, tray: TrayId) {
        self.record("destroy_tray");
        self.inner.lock().trays.shift_remove(&tray);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        host, match_display, screen_to_dip_rect_in, BrowserWindow, ProtocolBody, ProtocolRequest,
        ProtocolResponse,
    };
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn options(label: &str) -> WindowOptions {
        WindowOptions {
            label: label.to_string(),
            show: false,
            ..WindowOptions::default()
        }
    }

    #[test]
    fn the_fake_is_the_host_while_installed() {
        let fake = FakeHost::new();
        {
            let _guard = fake.install();
            assert_eq!(host().user_data_dir(), fake.root().join("userData"));
            assert!(host().user_data_dir().is_dir());
        }
        assert_ne!(host().user_data_dir(), fake.root().join("userData"));
    }

    #[test]
    fn the_temp_folder_goes_with_the_fake() {
        let fake = FakeHost::new();
        let root = fake.root().to_path_buf();
        assert!(root.is_dir());
        drop(fake);
        assert!(!root.exists());
    }

    #[test]
    fn paths_can_be_moved() {
        let fake = FakeHost::new();
        let moved = fake.root().join("elsewhere");
        fake.set_path(PathName::UserData, &moved);
        assert_eq!(fake.user_data_dir(), moved);
        assert_eq!(fake.path(PathName::Logs), moved.join("logs"));
        assert_eq!(
            fake.resources_dir(),
            fake.root().join("app").join("resources")
        );
    }

    #[tokio::test]
    async fn windows_show_load_and_close() {
        let fake = FakeHost::new();
        let host = fake.as_host();
        let events = Arc::new(Mutex::new(Vec::new()));
        let win = BrowserWindow::create(&host, options("main")).expect("window");
        let seen = events.clone();
        let _off = win.on(move |event| seen.lock().push(event.clone()));

        assert!(!win.is_visible());
        win.load(WindowContent::App {
            query: IndexMap::from([("mock".to_string(), "1".to_string())]),
        })
        .await
        .expect("loaded");
        assert_eq!(win.url(), "playout://app/index.html?mock=1");
        assert!(events.lock().contains(&WindowEvent::ReadyToShow));

        win.show();
        assert!(win.is_visible() && win.is_focused());
        win.minimize();
        assert!(win.is_minimized() && win.is_visible() && !win.is_focused());
        win.restore();
        win.hide();
        assert!(!win.is_visible());

        // A close guard keeps the window; without it the window goes.
        let keep = Arc::new(AtomicBool::new(true));
        let guard = keep.clone();
        let _off_close = win.on_close(move || guard.load(Ordering::SeqCst));
        win.close();
        assert!(!win.is_destroyed());
        keep.store(false, Ordering::SeqCst);
        win.close();
        assert!(win.is_destroyed());
        assert_eq!(events.lock().last(), Some(&WindowEvent::Closed));
        assert_eq!(
            fake.calls_of("load"),
            vec!["main playout://app/index.html?mock=1".to_string()]
        );
    }

    #[tokio::test]
    async fn a_failed_load_is_reported() {
        let fake = FakeHost::new();
        let win = BrowserWindow::create(&fake.as_host(), options("main")).expect("window");
        fake.fail_next_load(LoadError::aborted("data:text/html,x"));
        let err = win.load_url("data:text/html,x").await.expect_err("fails");
        assert!(err.is_aborted());
        assert_eq!(win.url(), "");
    }

    #[test]
    fn navigation_guards_and_popups() {
        let fake = FakeHost::new();
        let win = BrowserWindow::create(&fake.as_host(), options("auth:steam")).expect("window");
        let _off = win.on_navigation(|request| !request.url.starts_with("https://store.example/"));
        assert!(fake.navigate(win.id(), "https://store.example/login"));
        assert!(!fake.navigate(win.id(), "https://elsewhere.example/"));
        assert_eq!(win.url(), "https://store.example/login");

        // No handler: a new window is denied.
        assert_eq!(
            fake.open_window(win.id(), "https://store.example/2fa"),
            None
        );
        win.set_window_open_handler(|url| {
            if url.starts_with("https://store.example/") {
                WindowOpenDecision::Allow
            } else {
                WindowOpenDecision::Deny
            }
        });
        let child = fake
            .open_window(win.id(), "https://store.example/2fa")
            .expect("popup");
        assert_eq!(win.child_windows().len(), 1);
        assert_eq!(fake.open_window(win.id(), "https://ads.example/"), None);
        // The popup closes with its parent.
        win.destroy();
        assert!(fake.is_destroyed(child));
    }

    #[test]
    fn keys_can_be_kept_from_the_page() {
        let fake = FakeHost::new();
        let win = BrowserWindow::create(&fake.as_host(), options("main")).expect("window");
        let toggled = win.clone();
        let _off = win.on_input(move |input| {
            if input.kind == InputKind::KeyDown && input.key == "F11" {
                toggled.set_fullscreen(!toggled.is_fullscreen());
                return true;
            }
            false
        });
        assert!(fake.press_key(win.id(), "F11"));
        assert!(win.is_fullscreen());
        assert!(!fake.press_key(win.id(), "a"));
    }

    #[test]
    fn a_quit_can_be_held_back() {
        let fake = FakeHost::new();
        let win = BrowserWindow::create(&fake.as_host(), options("main")).expect("window");
        let saving = Arc::new(AtomicBool::new(true));
        let guard = saving.clone();
        let _off = fake
            .state()
            .on_before_quit(move || guard.load(Ordering::SeqCst));
        fake.quit();
        assert!(!fake.has_quit() && !win.is_destroyed());
        saving.store(false, Ordering::SeqCst);
        fake.quit();
        assert!(fake.has_quit() && win.is_destroyed());
        assert_eq!(fake.exit_code(), None);
    }

    #[tokio::test]
    async fn the_shell_is_recorded() {
        let fake = FakeHost::new();
        fake.open_external("https://example.com/")
            .await
            .expect("opened");
        let file = fake.root().join("userData").join("old.txt");
        std::fs::write(&file, "x").expect("written");
        fake.trash_item(&file).await.expect("trashed");
        assert!(!file.exists());
        fake.clipboard_write_text("abc");
        assert_eq!(fake.clipboard_read_text(), "abc");
        fake.fail("open_path");
        assert!(fake.open_path(&file).await.is_err());
        assert_eq!(
            fake.calls_of("open_external"),
            vec!["https://example.com/".to_string()]
        );

        fake.answer_open_dialog(&[Path::new("C:\\Games")]);
        let picked = fake
            .show_open_dialog(None, OpenDialogOptions::default())
            .await
            .expect("dialog");
        assert_eq!(picked.file_paths, vec![PathBuf::from("C:\\Games")]);
        let again = fake
            .show_open_dialog(None, OpenDialogOptions::default())
            .await
            .expect("dialog");
        assert!(again.canceled);
    }

    #[tokio::test]
    async fn protocols_answer_through_the_state() {
        let fake = FakeHost::new();
        fake.register_protocol(
            "media",
            Arc::new(|request: ProtocolRequest| async move {
                if request.url.ends_with("/cover.jpg") {
                    ProtocolResponse::new(200, ProtocolBody::Bytes(vec![1, 2, 3]))
                        .with_header("Cache-Control", "no-store")
                } else {
                    ProtocolResponse::not_found()
                }
            }),
        );
        let found = fake
            .state()
            .handle_protocol(ProtocolRequest::get("media://cache/a/cover.jpg"))
            .await
            .expect("handled");
        assert_eq!(found.status, 200);
        assert_eq!(found.header("cache-control"), Some("no-store"));
        assert_eq!(found.body.into_bytes().await.expect("bytes"), vec![1, 2, 3]);
        let missing = fake
            .state()
            .handle_protocol(ProtocolRequest::get("media://cache/a/none.jpg"))
            .await
            .expect("handled");
        assert_eq!(missing.status, 404);
        assert!(fake
            .state()
            .handle_protocol(ProtocolRequest::get("other://x"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_file_body_reads_its_range() {
        let dir = TempDir::new("body");
        let file = dir.path().join("track.bin");
        std::fs::write(&file, b"0123456789").expect("written");
        let part = ProtocolBody::File {
            path: file.clone(),
            start: 2,
            length: Some(3),
        };
        assert_eq!(part.into_bytes().await.expect("read"), b"234");
        assert_eq!(
            ProtocolBody::file(&file).into_bytes().await.expect("read"),
            b"0123456789"
        );
    }

    #[test]
    fn displays_are_matched() {
        let left = Display {
            id: 1,
            bounds: Bounds::new(0, 0, 1920, 1080),
            work_area: Bounds::new(0, 0, 1920, 1040),
            scale_factor: 1.0,
            primary: true,
            physical_bounds: Some(Bounds::new(0, 0, 1920, 1080)),
            device_name: None,
        };
        let right = Display {
            id: 2,
            bounds: Bounds::new(1920, 0, 1280, 720),
            work_area: Bounds::new(1920, 0, 1280, 680),
            scale_factor: 2.0,
            primary: false,
            physical_bounds: Some(Bounds::new(1920, 0, 2560, 1440)),
            device_name: None,
        };
        let displays = vec![left.clone(), right.clone()];
        assert_eq!(
            match_display(&displays, Bounds::new(100, 100, 300, 300)).map(|d| d.id),
            Some(1)
        );
        assert_eq!(
            match_display(&displays, Bounds::new(1800, 0, 1000, 500)).map(|d| d.id),
            Some(2)
        );
        // Nothing overlaps: the nearest one.
        assert_eq!(
            match_display(&displays, Bounds::new(5000, 0, 10, 10)).map(|d| d.id),
            Some(2)
        );
        // Physical pixels on the 200 % monitor become half as many device-independent ones.
        assert_eq!(
            screen_to_dip_rect_in(&displays, Bounds::new(1920, 0, 2560, 1440)),
            Bounds::new(1920, 0, 1280, 720)
        );
        assert_eq!(
            screen_to_dip_rect_in(&displays, Bounds::new(10, 20, 300, 200)),
            Bounds::new(10, 20, 300, 200)
        );

        let fake = FakeHost::new();
        fake.set_displays(displays);
        assert_eq!(fake.primary_display().id, 1);
        assert_eq!(fake.display_matching(Bounds::new(2000, 10, 100, 100)).id, 2);
    }

    #[test]
    fn a_bitmap_becomes_a_png() {
        // 2x1: one blue pixel, one half-transparent red one (stored blue-green-red-alpha).
        let bitmap = Bitmap {
            width: 2,
            height: 1,
            bgra: vec![255, 0, 0, 255, 0, 0, 255, 128],
        };
        let png = bitmap.to_png();
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..24], &[0, 0, 0, 2, 0, 0, 0, 1]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
        // The pixel data, inflated again: filter byte, then red-green-blue-alpha.
        let idat_len = u32::from_be_bytes([png[33], png[34], png[35], png[36]]) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut raw = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::ZlibDecoder::new(&png[41..41 + idat_len]),
            &mut raw,
        )
        .expect("inflated");
        assert_eq!(raw, vec![0, 0, 0, 255, 255, 255, 0, 0, 128]);

        let cropped = bitmap.crop(Bounds::new(1, 0, 5, 5));
        assert_eq!((cropped.width, cropped.height), (1, 1));
        assert_eq!(cropped.bgra, vec![0, 0, 255, 128]);
    }

    #[test]
    fn tray_icons_are_kept() {
        let fake = FakeHost::new();
        let clicked = Arc::new(Mutex::new(Vec::new()));
        let seen = clicked.clone();
        let _off = fake.state().subscribe(Arc::new(move |event: &HostEvent| {
            if let HostEvent::TrayMenuClick { id, .. } = event {
                seen.lock().push(id.clone());
            }
        }));
        let tray = fake
            .create_tray(TrayOptions {
                icon: PathBuf::from("icon.png"),
                tooltip: "PlayOut".to_string(),
                menu: vec![
                    TrayMenuItem::item("open", "Open PlayOut"),
                    TrayMenuItem::Separator,
                ],
            })
            .expect("tray");
        fake.tray_menu_click(tray, "open");
        assert_eq!(*clicked.lock(), vec!["open".to_string()]);
        fake.destroy_tray(tray);
        assert!(fake.trays().is_empty());
        fake.fail("create_tray");
        assert!(fake
            .create_tray(TrayOptions {
                icon: PathBuf::new(),
                tooltip: String::new(),
                menu: Vec::new(),
            })
            .is_err());
    }
}
