//! The UI thread: the program's main thread, which runs Dioxus' event loop and owns every window.
//!
//! Work for it arrives through [`Shared::post`]; a hidden window gets a message for it, so the work runs between two
//! messages, never inside an event of a web view or of Dioxus (WebView2 forbids making a web view there). The same
//! hidden window hears what Windows tells every program: sleep, the lock screen, displays.
//!
//! Dioxus makes further windows only from inside one of its own, so a first one, empty and never shown, stays for as
//! long as PlayOut runs (`root`).

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dioxus::desktop::tao::dpi::{PhysicalPosition, PhysicalSize};
use dioxus::desktop::tao::platform::windows::WindowBuilderExtWindows;
use dioxus::desktop::wry::WebViewExtWindows;
use dioxus::desktop::{Config, DesktopContext, WindowBuilder};
use dioxus::prelude::*;
use playout_core::host::{
    AppHost, Display, HostEvent, LoadError, TrayId, TrayMenuItem, WebPreferences, WindowContent,
    WindowEvent, WindowId, WindowKind, WindowOptions,
};
use playout_core::logger::log;
use tray_icon::TrayIcon;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::TrySuspendCompletedHandler;
use windows::core::{w, Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::RegisterSuspendResumeNotification;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::host::DesktopHost;
use super::offscreen::Capture;
use super::page::{self, AppPageOptions, Page, WebPageOptions};
use super::shared::{Shared, WindowInfo, WM_RUN_QUEUE};
use super::shell::Shell;
use super::tray::{self, TrayPicture};
use super::{displays, freeze, processes};

/// The timer that looks whether the pages of closed windows are gone.
const BURY_TIMER: usize = 1;
const BURY_EVERY_MS: u32 = 40;
/// A page that did not end by then is taken down with its window.
const BURY_WAIT: Duration = Duration::from_secs(20);
/// How long a quit waits for the web views to close (they write their cookies and storage).
const QUIT_WAIT: Duration = Duration::from_secs(3);
/// When the first window of Dioxus is put to sleep: its page has nothing to do after it started.
const ROOT_SLEEP_AFTER: Duration = Duration::from_secs(2);

type Later = Box<dyn FnOnce(&Ui)>;

/// A closed window whose pages are still ending.
struct Buried {
    hwnd: HWND,
    pages: Vec<Rc<Page>>,
    since: Instant,
}

pub struct Ui {
    pub host: Arc<DesktopHost>,
    pub shared: Arc<Shared>,
    shells: RefCell<HashMap<WindowId, Rc<Shell>>>,
    buried: RefCell<Vec<Buried>>,
    captures: RefCell<HashMap<WindowId, Capture>>,
    frame_rates: RefCell<HashMap<WindowId, u32>>,
    trays: RefCell<HashMap<TrayId, TrayIcon>>,
    root: RefCell<Option<DesktopContext>>,
    later: RefCell<VecDeque<Later>>,
    running: Cell<bool>,
    control: HWND,
    icon: HICON,
    taskbar: OnceCell<Option<ITaskbarList>>,
    displays: RefCell<Vec<Display>>,
    asleep: Cell<bool>,
    quitting_since: Cell<Option<Instant>>,
}

thread_local! {
    static UI: OnceCell<Rc<Ui>> = const { OnceCell::new() };
}

/// The UI thread's state; `None` on every other thread.
pub fn with_ui<T>(f: impl FnOnce(&Ui) -> T) -> Option<T> {
    let ui = UI.try_with(|ui| ui.get().cloned()).ok().flatten()?;
    Some(f(&ui))
}

/// Run `f` on the UI thread once the event that is being handled is over. From the UI thread only.
pub fn later(f: impl FnOnce(&Ui) + 'static) {
    with_ui(|ui| {
        ui.later.borrow_mut().push_back(Box::new(f));
        ui.shared.wake();
    });
}

// ---------------------------------------------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------------------------------------------

/// Run the event loop on this thread, the program's first, until the program ends.
pub fn run(host: Arc<DesktopHost>) -> ! {
    // Dioxus catches a component's panic and shows it in the page.
    playout_shared::panics::set_caught_elsewhere(playout_ui::rt::is_rendering);
    let shared = host.shared().clone();
    // SAFETY: no window exists yet. It fails when a manifest or a parent set it already: then it is set.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    displays::force_scale_from(&shared.state.switches());
    tray::listen(&shared);
    let control = create_control();
    let ui = Rc::new(Ui {
        shared: shared.clone(),
        shells: RefCell::default(),
        buried: RefCell::default(),
        captures: RefCell::default(),
        frame_rates: RefCell::default(),
        trays: RefCell::default(),
        root: RefCell::new(None),
        later: RefCell::default(),
        running: Cell::new(false),
        control,
        icon: load_icon(&host),
        taskbar: OnceCell::new(),
        displays: RefCell::new(displays::displays()),
        asleep: Cell::new(false),
        quitting_since: Cell::new(None),
        host: host.clone(),
    });
    UI.with(|slot| {
        let _ = slot.set(ui);
    });

    let window = WindowBuilder::new()
        .with_title("PlayOut")
        .with_parent_window(control.0 as isize)
        .with_decorations(false)
        // Else tao keeps room for a shadow around the page.
        .with_undecorated_shadow(false)
        .with_focused(false)
        .with_position(PhysicalPosition::new(0, 0))
        .with_inner_size(PhysicalSize::new(1, 1));
    let config = page::common_config(&host, Config::new())
        .with_window(window)
        .with_menu(None)
        .with_disable_context_menu(true)
        // PlayOut decides when it ends (closed to the tray, it has no visible window).
        .with_exits_when_last_window_closes(false)
        .with_tray_icon_show_window_on_click(false);
    dioxus::desktop::launch::launch_virtual_dom(VirtualDom::new(EmptyRoot), config)
}

#[component]
fn EmptyRoot() -> Element {
    use_hook(|| {
        let context = dioxus::desktop::window();
        with_ui(|ui| ui.started(context));
    });
    use_effect(|| {
        spawn(async {
            tokio::time::sleep(ROOT_SLEEP_AFTER).await;
            with_ui(Ui::put_root_to_sleep);
        });
    });
    rsx! {}
}

const CONTROL_CLASS: PCWSTR = w!("PlayOutControl");

/// The hidden window. An ordinary top-level one: Windows' broadcasts do not reach message-only windows.
fn create_control() -> HWND {
    // SAFETY: the class is complete and copied by the call; the window belongs to this thread.
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(control_procedure),
            hInstance: instance.into(),
            lpszClassName: CONTROL_CLASS,
            ..Default::default()
        });
        let control = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CONTROL_CLASS,
            w!("PlayOut"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .unwrap_or_else(|err| panic!("PlayOut could not make its first window: {err}"));
        // Either may fail (a session without a terminal server): those events are then never reported.
        let _ = WTSRegisterSessionNotification(control, NOTIFY_FOR_THIS_SESSION);
        let _ = RegisterSuspendResumeNotification(HANDLE(control.0), DEVICE_NOTIFY_WINDOW_HANDLE);
        control
    }
}

/// `resources/icon.png` as a window icon (the packaged program has it as its own too).
fn load_icon(host: &DesktopHost) -> HICON {
    let Ok(png) = std::fs::read(host.resources_dir().join("icon.png")) else {
        return HICON::default();
    };
    // SAFETY: reads `png` for the length of the call. Windows takes a PNG as the picture of an icon.
    unsafe {
        let size = GetSystemMetrics(SM_CXICON);
        CreateIconFromResourceEx(&png, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
    }
    .unwrap_or_default()
}

unsafe extern "system" fn control_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_RUN_QUEUE => {
            with_ui(Ui::run_queue);
            return LRESULT(0);
        }
        freeze::WM_ALIVE => {
            freeze::answered(wparam);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == BURY_TIMER => {
            with_ui(Ui::bury);
            return LRESULT(0);
        }
        WM_POWERBROADCAST => {
            with_ui(|ui| match wparam.0 as u32 {
                PBT_APMSUSPEND => ui.power(true),
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => ui.power(false),
                _ => {}
            });
            return LRESULT(1);
        }
        WM_WTSSESSION_CHANGE => {
            with_ui(|ui| match wparam.0 as u32 {
                WTS_SESSION_LOCK => ui.shared.state.emit(HostEvent::LockScreen),
                WTS_SESSION_UNLOCK => ui.shared.state.emit(HostEvent::UnlockScreen),
                _ => {}
            });
        }
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => {
            with_ui(Ui::displays_changed);
        }
        _ => {}
    }
    // SAFETY: the default handling of a window's own message.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

// ---------------------------------------------------------------------------------------------------------------
// The thread's work
// ---------------------------------------------------------------------------------------------------------------

impl Ui {
    /// Dioxus runs: windows can be made, and what was asked for so far is done now.
    fn started(&self, context: DesktopContext) {
        *self.root.borrow_mut() = Some(context);
        self.shared.set_control(self.control);
        self.shared.ready.send_replace(true);
        freeze::watch(self.control);
    }

    /// Suspend the empty first page: it keeps a process that has nothing to do.
    fn put_root_to_sleep(&self) {
        let Some(root) = self.root() else { return };
        // SAFETY: calls on live objects of this thread.
        unsafe {
            let _ = root.webview.controller().SetIsVisible(false);
            if let Ok(core) = root.webview.webview().cast::<ICoreWebView2_3>() {
                let _ =
                    core.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))));
            }
        }
    }

    pub fn root(&self) -> Option<DesktopContext> {
        self.root.borrow().clone()
    }

    pub fn icon(&self) -> HICON {
        self.icon
    }

    pub fn shell(&self, window: WindowId) -> Option<Rc<Shell>> {
        self.shells.borrow().get(&window).cloned()
    }

    /// Do what is queued, in order. Making a web view runs a message loop inside: what arrives meanwhile waits for
    /// the turn that is under way.
    fn run_queue(&self) {
        if self.root.borrow().is_none() || self.running.replace(true) {
            return;
        }
        loop {
            if let Some(command) = self.shared.next_command() {
                command(self);
                continue;
            }
            let next = self.later.borrow_mut().pop_front();
            match next {
                Some(next) => next(self),
                None => break,
            }
        }
        self.running.set(false);
    }

    fn power(&self, asleep: bool) {
        // Told twice (the broadcast and the registration).
        if self.asleep.replace(asleep) != asleep {
            self.shared.state.emit(if asleep {
                HostEvent::Suspend
            } else {
                HostEvent::Resume
            });
        }
    }

    fn displays_changed(&self) {
        let now = displays::displays();
        let before = self.displays.replace(now.clone());
        if now == before {
            return;
        }
        let known = |list: &[Display], id: i64| list.iter().any(|d| d.id == id);
        for display in &now {
            if !known(&before, display.id) {
                self.shared.state.emit(HostEvent::DisplayAdded);
            }
        }
        for display in &before {
            if !known(&now, display.id) {
                self.shared.state.emit(HostEvent::DisplayRemoved);
            }
        }
        if now
            .iter()
            .any(|d| before.iter().any(|b| b.id == d.id && b != d))
        {
            self.shared.state.emit(HostEvent::DisplayMetricsChanged);
        }
    }

    /// Give a window its button in the taskbar, or take it away (`setSkipTaskbar`).
    pub fn set_taskbar_button(&self, hwnd: HWND, shown: bool) {
        let taskbar = self.taskbar.get_or_init(|| {
            // SAFETY: COM is initialized on this thread by the event loop.
            unsafe {
                let taskbar: ITaskbarList =
                    CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER).ok()?;
                taskbar.HrInit().ok()?;
                Some(taskbar)
            }
        });
        if let Some(taskbar) = taskbar {
            // SAFETY: calls on a live object of this thread.
            let _ = unsafe {
                if shown {
                    taskbar.AddTab(hwnd)
                } else {
                    taskbar.DeleteTab(hwnd)
                }
            };
        }
    }

    // --- windows ----------------------------------------------------------------

    /// Make the window that `create_window` announced.
    pub fn create(&self, window: WindowId, options: WindowOptions) {
        if self.shared.read(window, |_| ()).is_none() {
            // Destroyed before it was made.
            return;
        }
        let (show, fullscreen) = (options.show, options.fullscreen);
        match Shell::create(self, window, options) {
            Ok(shell) => {
                self.shells.borrow_mut().insert(window, shell.clone());
                shell.finish();
                let hwnd = shell.hwnd.0 as isize;
                self.shared.update(window, |w| w.hwnd = hwnd);
                shell.arrange(&self.shared);
                if fullscreen {
                    shell.set_fullscreen(self, true);
                }
                if shell.options.kind == WindowKind::Offscreen {
                    shell.show_offscreen();
                } else if show {
                    shell.show(self, shell.options.focusable);
                }
            }
            Err(err) => {
                log::error!("a window could not be made: {err:#}");
                self.shared.windows.lock().shift_remove(&window);
                self.shared.emit(window, WindowEvent::Closed);
            }
        }
    }

    /// The user or `win.close()` wants the window gone; its guards decide.
    pub fn close_requested(&self, window: WindowId) {
        if self.shell(window).is_some() && self.shared.state.close_requested(window) {
            self.destroy(window);
        }
    }

    pub fn destroy(&self, window: WindowId) {
        self.remove(window, false);
    }

    /// Windows destroyed the window itself, together with its parent.
    pub fn lost(&self, window: WindowId) {
        self.remove(window, true);
    }

    fn remove(&self, window: WindowId, lost: bool) {
        for child in self.children(window) {
            self.remove(child, false);
        }
        let shell = self.shells.borrow_mut().remove(&window);
        self.captures.borrow_mut().remove(&window);
        self.frame_rates.borrow_mut().remove(&window);
        if let Some(shell) = shell {
            // The parent takes input again before this window goes, or Windows activates another program.
            shell.set_modal(self, false);
            if !lost {
                // SAFETY: a window of this thread.
                let _ = unsafe { ShowWindow(shell.hwnd, SW_HIDE) };
            }
            let pages = shell.take_pages();
            for page in &pages {
                page.close();
            }
            self.bury_later(if lost { HWND::default() } else { shell.hwnd }, pages);
        }
        // Dropped with whoever waits for its load: they hear that it was aborted.
        let info = self.shared.windows.lock().shift_remove(&window);
        let Some(info) = info else { return };
        self.shared.emit(window, WindowEvent::Closed);
        if info.kind == WindowKind::Window
            && !self.shared.quitting.load(Ordering::SeqCst)
            && !self
                .shared
                .windows
                .lock()
                .values()
                .any(|w| w.kind == WindowKind::Window)
        {
            self.shared.state.emit(HostEvent::WindowAllClosed);
        }
    }

    fn children(&self, window: WindowId) -> Vec<WindowId> {
        self.shared
            .windows
            .lock()
            .iter()
            .filter(|(_, w)| w.parent == Some(window))
            .map(|(id, _)| *id)
            .collect()
    }

    fn bury_later(&self, hwnd: HWND, pages: Vec<Rc<Page>>) {
        self.buried.borrow_mut().push(Buried {
            hwnd,
            pages,
            since: Instant::now(),
        });
        // SAFETY: a window of this thread; the timer's message goes to its procedure.
        unsafe { SetTimer(Some(self.control), BURY_TIMER, BURY_EVERY_MS, None) };
    }

    /// Destroy the closed windows whose pages have ended.
    fn bury(&self) {
        let waiting = self.buried.take();
        let (done, waiting): (Vec<Buried>, Vec<Buried>) = waiting.into_iter().partition(|b| {
            b.pages.iter().all(|page| page.is_gone()) || b.since.elapsed() > BURY_WAIT
        });
        self.buried.borrow_mut().extend(waiting);
        for buried in done {
            if !buried.hwnd.is_invalid() {
                // SAFETY: a window of this thread that nothing refers to any more.
                let _ = unsafe { DestroyWindow(buried.hwnd) };
            }
        }
        let empty = self.buried.borrow().is_empty();
        if let Some(since) = self.quitting_since.get() {
            if empty || since.elapsed() > QUIT_WAIT {
                self.quitting_since.set(None);
                self.end();
            }
        } else if empty {
            // SAFETY: a timer of a window of this thread.
            let _ = unsafe { KillTimer(Some(self.control), BURY_TIMER) };
        }
    }

    /// The quit passed its guards: close every window, then end. A window that refuses to close holds the quit back,
    /// as in Electron.
    pub fn quit(&self) {
        if self.shared.quitting.load(Ordering::SeqCst) {
            return;
        }
        let windows: Vec<WindowId> = self.shared.windows.lock().keys().copied().collect();
        for window in &windows {
            if !self.shared.state.close_requested(*window) {
                log::info!("the quit was held back by a window");
                return;
            }
        }
        self.shared.quitting.store(true, Ordering::SeqCst);
        for window in windows {
            self.destroy(window);
        }
        self.trays.borrow_mut().clear();
        self.quitting_since.set(Some(Instant::now()));
        // Looks at once when there was no window.
        self.bury_later(HWND::default(), Vec::new());
    }

    fn end(&self) {
        self.shared.state.emit(HostEvent::WillQuit);
        self.host.exit(0);
    }

    // --- pages -------------------------------------------------------------------

    /// Start the load `generation` of a window.
    pub fn load(&self, window: WindowId, generation: u64, content: WindowContent, url: String) {
        if !self.shared.is_current_load(window, generation) {
            return;
        }
        let Some(shell) = self.shell(window) else {
            return;
        };
        match content {
            WindowContent::App { .. } => self.load_app(&shell, generation, &url),
            WindowContent::Url(_) => self.load_url(&shell, generation, &url),
        }
    }

    fn load_app(&self, shell: &Rc<Shell>, generation: u64, url: &str) {
        page::announce_start(&self.shared, shell.id, url);
        let opened = page::open_app(
            self,
            AppPageOptions {
                window: shell.id,
                generation,
                shell: shell.hwnd,
                size: shell.client_size(),
                url,
                transparent: shell.options.transparent
                    || shell.options.kind == WindowKind::Offscreen,
                scale: shell.page_scale(),
            },
        );
        match opened {
            Some(page) => self.set_incoming(shell, page),
            None => self.load_failed(shell.id, generation, LoadError::failed(url)),
        }
    }

    fn load_url(&self, shell: &Rc<Shell>, generation: u64, url: &str) {
        let current = shell.page.borrow().clone().filter(|page| !page.is_app());
        let page = match current {
            Some(page) => {
                // A page of the UI that was on its way is no longer wanted.
                let incoming = shell.incoming.borrow_mut().take();
                if let Some(incoming) = incoming {
                    incoming.close();
                    self.bury_later(HWND::default(), vec![incoming]);
                }
                page
            }
            None => match self.open_web(shell, generation, None) {
                Ok(page) => page,
                Err(err) => {
                    log::error!("a web view could not be made: {err:#}");
                    self.load_failed(shell.id, generation, LoadError::failed(url));
                    return;
                }
            },
        };
        if let Err(err) = page.navigate(generation, url) {
            log::warn!("an address could not be opened: {err}");
            self.load_failed(
                shell.id,
                generation,
                LoadError {
                    code: -300,
                    description: "ERR_INVALID_URL".to_string(),
                    url: url.to_string(),
                },
            );
        }
    }

    fn open_web(
        &self,
        shell: &Rc<Shell>,
        generation: u64,
        opener: Option<&ICoreWebView2>,
    ) -> anyhow::Result<Rc<Page>> {
        let page = page::open_web(
            self,
            WebPageOptions {
                window: shell.id,
                generation,
                shell: shell.hwnd,
                size: shell.client_size(),
                preferences: &shell.options.web_preferences,
                background: shell.background.get(),
                scale: shell.page_scale(),
                gestures: shell.options.kind == WindowKind::ChildView,
                opener,
            },
        )?;
        self.set_incoming(shell, page.clone());
        Ok(page)
    }

    fn set_incoming(&self, shell: &Shell, page: Rc<Page>) {
        let replaced = shell.incoming.replace(Some(page));
        if let Some(replaced) = replaced {
            replaced.close();
            self.bury_later(HWND::default(), vec![replaced]);
        }
    }

    fn load_failed(&self, window: WindowId, generation: u64, error: LoadError) {
        self.shared.update(window, |w| w.loading = false);
        self.shared.emit(
            window,
            WindowEvent::DidFailLoad {
                error_code: error.code,
                error_description: error.description.clone(),
                url: error.url.clone(),
                is_main_frame: true,
            },
        );
        self.shared.emit(window, WindowEvent::DidStopLoading);
        self.shared.finish_load(window, generation, Err(error));
    }

    /// A new page has something to show: it takes the place of the one before.
    pub fn reveal_page(&self, window: WindowId, page: &Rc<Page>) {
        let Some(shell) = self.shell(window) else {
            return;
        };
        let is_incoming =
            matches!(&*shell.incoming.borrow(), Some(incoming) if Rc::ptr_eq(incoming, page));
        if !is_incoming {
            return;
        }
        shell.incoming.borrow_mut().take();
        let old = shell.page.replace(Some(page.clone()));
        let (width, height) = shell.client_size();
        page.reveal(width, height);
        shell.place_grips();
        shell.update_activity();
        if !page.is_app() {
            self.shared.update(window, |w| w.events = None);
        }
        if shell.is_active() {
            page.focus();
        }
        if let Some(old) = old {
            // Not inside the event that brought the new page.
            later(move |ui| {
                old.close();
                ui.bury_later(HWND::default(), vec![old]);
            });
        }
    }

    /// The first render of a page of the UI is on the page.
    pub fn app_page_ready(&self, page: &Rc<Page>) {
        let window = page.window;
        let newest = self.shared.is_current_load(window, page.generation);
        if !newest {
            // Replaced or closed meanwhile; whoever did that also ends it.
            return;
        }
        self.reveal_page(window, page);
        let url = page.url.clone();
        let title = playout_ui::boot::WINDOW_TITLE.to_string();
        self.shared.update(window, |w| {
            w.url = url.clone();
            w.title = title;
            w.loading = false;
            w.can_go_back = false;
            w.can_go_forward = false;
        });
        self.shared.emit(window, WindowEvent::DidNavigate { url });
        self.shared.emit(window, WindowEvent::DidFinishLoad);
        self.shared.emit(window, WindowEvent::DidStopLoading);
        self.shared.finish_load(window, page.generation, Ok(()));
        self.ready_to_show(window);
        if let Some(core) = page.core() {
            processes::refresh(&self.shared, window, core);
        }
    }

    /// The window has a first page to show (`ready-to-show`, once in the window's life).
    pub fn ready_to_show(&self, window: WindowId) {
        if let Some(shell) = self.shell(window) {
            if !shell.ready_to_show.replace(true) {
                self.shared.emit(window, WindowEvent::ReadyToShow);
            }
        }
    }

    /// The page named itself: so does its window, unless its title is fixed.
    pub fn page_title(&self, window: WindowId, title: &str) {
        if let Some(shell) = self.shell(window) {
            if !shell.options.lock_title && !title.is_empty() {
                shell.set_title(title);
            }
        }
    }

    /// The web view that shows in a window.
    pub fn core(&self, window: WindowId) -> Option<ICoreWebView2> {
        let shell = self.shell(window)?;
        let page = shell
            .page
            .borrow()
            .clone()
            .or_else(|| shell.incoming.borrow().clone())?;
        page.core().cloned()
    }

    /// Open the window a page asked for, in the page's own session, and hand it to the page.
    pub fn open_popup(&self, opener: WindowId, args: &ICoreWebView2NewWindowRequestedEventArgs) {
        if let Err(err) = self.try_open_popup(opener, args) {
            log::warn!("a pop-up window could not be opened: {err:#}");
        }
    }

    fn try_open_popup(
        &self,
        opener: WindowId,
        args: &ICoreWebView2NewWindowRequestedEventArgs,
    ) -> anyhow::Result<()> {
        let (Some(shell), Some(core)) = (self.shell(opener), self.core(opener)) else {
            return Ok(());
        };
        let (mut width, mut height) = (None, None);
        // SAFETY: the arguments are kept alive by the event's deferral.
        unsafe {
            let features = args.WindowFeatures()?;
            let mut has_size = BOOL::default();
            features.HasSize(&mut has_size)?;
            if has_size.as_bool() {
                let (mut w, mut h) = (0, 0);
                features.Width(&mut w)?;
                features.Height(&mut h)?;
                width = i32::try_from(w).ok().filter(|w| *w >= 100);
                height = i32::try_from(h).ok().filter(|h| *h >= 100);
            }
        }
        let from = &shell.options;
        let options = WindowOptions {
            label: format!("{}:popup", from.label),
            width,
            height,
            use_content_size: true,
            show: false,
            parent: Some(opener),
            always_on_top: from.always_on_top,
            auto_hide_menu_bar: true,
            title: from.title.clone(),
            background_color: from.background_color.clone(),
            web_preferences: WebPreferences {
                request_filter: from.web_preferences.request_filter.clone(),
                ..from.web_preferences.clone()
            },
            ..WindowOptions::default()
        };
        let child = self.host.announce_window(&options);
        self.create(child, options);
        let made = self
            .shell(child)
            .ok_or_else(|| anyhow::anyhow!("the window was not made"))?;
        // The listeners of the new window (its navigation guards) are set before it loads anything.
        self.shared
            .emit(opener, WindowEvent::ChildWindowCreated { child });
        let page = self.open_web(&made, 0, Some(&core))?;
        let view = page
            .core()
            .ok_or_else(|| anyhow::anyhow!("the web view was not made"))?;
        // SAFETY: a new web view of the opener's environment that has navigated nowhere, as the call wants it.
        unsafe { args.SetNewWindow(view)? };
        // Electron shows such a window at once.
        made.show(self, true);
        Ok(())
    }

    // --- offscreen pages ------------------------------------------------------------

    pub fn set_frame_rate(&self, window: WindowId, rate: u32) {
        self.frame_rates.borrow_mut().insert(window, rate);
        if let Some(capture) = self.captures.borrow().get(&window) {
            capture.set_rate(rate);
        }
    }

    pub fn start_painting(&self, window: WindowId) {
        let Some(shell) = self.shell(window) else {
            return;
        };
        if shell.options.kind != WindowKind::Offscreen {
            return;
        }
        if let Entry::Vacant(entry) = self.captures.borrow_mut().entry(window) {
            let rate = self.frame_rates.borrow().get(&window).copied();
            match Capture::new(&self.shared, window, shell.hwnd, rate.unwrap_or(60)) {
                Ok(capture) => {
                    entry.insert(capture);
                }
                Err(err) => {
                    log::error!("the offscreen page cannot be captured: {err}");
                    return;
                }
            }
        }
        if let Some(capture) = self.captures.borrow().get(&window) {
            capture.paint(true);
        }
    }

    pub fn stop_painting(&self, window: WindowId) {
        if let Some(capture) = self.captures.borrow().get(&window) {
            capture.paint(false);
        }
    }

    pub fn invalidate(&self, window: WindowId) {
        if let Some(capture) = self.captures.borrow().get(&window) {
            capture.invalidate();
        }
    }

    // --- tray -------------------------------------------------------------------------

    pub fn create_tray(
        &self,
        tray: TrayId,
        picture: TrayPicture,
        tooltip: &str,
        menu: &[TrayMenuItem],
    ) -> anyhow::Result<()> {
        let icon = tray::create(tray, picture, tooltip, menu)?;
        self.trays.borrow_mut().insert(tray, icon);
        Ok(())
    }

    pub fn set_tray_menu(&self, tray: TrayId, menu: &[TrayMenuItem]) {
        if let Some(icon) = self.trays.borrow().get(&tray) {
            if let Err(err) = tray::set_menu(icon, tray, menu) {
                log::warn!("the tray icon's menu could not be changed: {err:#}");
            }
        }
    }

    pub fn destroy_tray(&self, tray: TrayId) {
        let icon = self.trays.borrow_mut().remove(&tray);
        drop(icon);
    }
}

/// Note a new window for every thread to see, before it is made.
pub fn note_window(shared: &Shared, window: WindowId, options: &WindowOptions) {
    let bounds = super::shell::first_bounds(shared, options);
    shared
        .windows
        .lock()
        .insert(window, WindowInfo::new(options, bounds));
}
