//! What a window shows. Both kinds are a child window of the shell, so a window can change from one to the other:
//!
//! * PlayOut's own UI is a Dioxus window (its own `VirtualDom`, stores and listeners), made a child of the shell;
//! * an address (a store's sign-in page, a Steam page, the parked page) is a plain web view of wry.
//!
//! A new page is made hidden and takes the old one's place when it has something to show, as a browser window keeps
//! the old document until the new one commits.

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use dioxus::desktop::tao::dpi::{PhysicalPosition, PhysicalSize};
use dioxus::desktop::tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use dioxus::desktop::wry::{
    self, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows, WebViewExtWindows,
};
use dioxus::desktop::{Config, DesktopContext, WeakDesktopContext, WindowBuilder};
use dioxus::prelude::*;
use playout_core::host::{
    ProtocolRequest, ProtocolResponse, WebPreferences, WindowEvent, WindowHost, WindowId,
};
use playout_core::logger::log;
use playout_shared::api::EventHub;
use playout_shared::panics::{catch_panic_async, panic_text};
use playout_ui::boot::{self, WindowBoot};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IsWindow, SetWindowPos, ShowWindow, HWND_TOP, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
};

use super::com::{self, Navigation};
use super::dialogs::Win32Parent;
use super::host::DesktopHost;
use super::shared::Shared;
use super::ui::{self, Ui};
use crate::window_api::WindowApi;

/// How long a new page of the UI gets to confirm its first render before it is shown anyway.
const FIRST_RENDER_WAIT: Duration = Duration::from_secs(5);

/// The switches every web view starts with. WebView2 wants the same ones from every web view that shares a data
/// folder, so there is one list:
/// * the features wry turns off by default (it does so only while it is given no switches);
/// * a page keeps running at full speed while its window is covered or hidden (`backgroundThrottling: false`: the
///   overlay's music, the main page behind a game). Pages that may be slowed down are told so one by one
///   ([`Page::set_active`]);
/// * sound may start without a click: a controller's button is not one to Chromium.
pub fn browser_arguments(shared: &Shared) -> String {
    let mut arguments = vec![
        "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,CalculateNativeWinOcclusion"
            .to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-background-timer-throttling".to_string(),
        "--autoplay-policy=no-user-gesture-required".to_string(),
        // Edge loads a page that failed again by itself (at a resize, when the network changes); Electron did not.
        "--disable-auto-reload".to_string(),
    ];
    arguments.extend(shared.state.switches());
    arguments.join(" ")
}

enum Kind {
    /// The Dioxus window, once its page runs.
    App {
        desktop: RefCell<Option<WeakDesktopContext>>,
    },
    Web {
        view: RefCell<Option<WebView>>,
        /// wry wants it alive as long as the web view.
        _context: WebContext,
        navigation: Rc<Navigation>,
    },
}

pub struct Page {
    pub window: WindowId,
    /// The load that made it.
    pub generation: u64,
    /// The address of a page of the UI (a web view knows its own).
    pub url: String,
    /// The page's child window in the shell (null until it exists).
    child: Cell<HWND>,
    kind: Kind,
    controller: OnceCell<ICoreWebView2Controller>,
    core: OnceCell<ICoreWebView2>,
    /// Physical pixels a CSS pixel, when it is not the display's own scale.
    scale: Option<f64>,
    closed: Cell<bool>,
}

impl Page {
    pub fn is_app(&self) -> bool {
        matches!(self.kind, Kind::App { .. })
    }

    /// The web view, once it exists.
    pub fn core(&self) -> Option<&ICoreWebView2> {
        self.core.get().filter(|_| !self.closed.get())
    }

    /// Fill `width` x `height` physical pixels of the shell.
    pub fn resize(&self, width: i32, height: i32) {
        match &self.kind {
            // The web view in it follows its window.
            Kind::App { .. } => self.place(width, height, false),
            Kind::Web { view, .. } => {
                if let Some(view) = &*view.borrow() {
                    let _ = view.set_bounds(wry::Rect {
                        position: wry::dpi::PhysicalPosition::new(0, 0).into(),
                        size: wry::dpi::PhysicalSize::new(width, height).into(),
                    });
                }
            }
        }
    }

    fn place(&self, width: i32, height: i32, show: bool) {
        let child = self.child.get();
        if child.is_invalid() {
            return;
        }
        let mut flags = SWP_NOACTIVATE;
        if show {
            flags |= SWP_SHOWWINDOW;
        }
        // SAFETY: a window of this thread, or a dead handle (an error).
        let _ = unsafe { SetWindowPos(child, Some(HWND_TOP), 0, 0, width, height, flags) };
    }

    /// Put the page in front, over the one it replaces.
    pub fn reveal(&self, width: i32, height: i32) {
        if let Kind::Web { view, .. } = &self.kind {
            if let Some(view) = &*view.borrow() {
                let _ = view.set_visible(true);
            }
        }
        self.resize(width, height);
        if self.is_app() {
            self.place(width, height, true);
        }
    }

    /// Give the page the keyboard.
    pub fn focus(&self) {
        if let Some(controller) = self.controller.get().filter(|_| !self.closed.get()) {
            // SAFETY: a call on a live object of this thread. It fails while the window is hidden.
            let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
        }
    }

    /// `false`: the page is out of sight and may be slowed down and give memory back.
    pub fn set_active(&self, active: bool) {
        let (Some(controller), Some(core)) = (self.controller.get(), self.core()) else {
            return;
        };
        // SAFETY: calls on live objects of this thread.
        unsafe {
            let _ = controller.SetIsVisible(active);
            if let Ok(core) = core.cast::<ICoreWebView2_19>() {
                let _ = core.SetMemoryUsageTargetLevel(if active {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                });
            }
        }
    }

    pub fn set_background(&self, (r, g, b, a): (u8, u8, u8, u8)) {
        let Some(controller) = self.controller.get().filter(|_| !self.closed.get()) else {
            return;
        };
        if let Ok(controller) = controller.cast::<ICoreWebView2Controller2>() {
            let color = COREWEBVIEW2_COLOR {
                R: r,
                G: g,
                B: b,
                // WebView2 takes fully transparent or opaque only.
                A: if a == 0 { 0 } else { 255 },
            };
            // SAFETY: a call on a live object of this thread.
            let _ = unsafe { controller.SetDefaultBackgroundColor(color) };
        }
    }

    /// Load an address in this web view for the load `generation`.
    pub fn navigate(&self, generation: u64, url: &str) -> windows::core::Result<()> {
        let (Kind::Web { navigation, .. }, Some(core)) = (&self.kind, self.core()) else {
            return Ok(());
        };
        navigation.expect(generation);
        // SAFETY: a call on a live object of this thread; the string outlives it.
        unsafe { core.Navigate(&HSTRING::from(url)) }
    }

    /// Run a history step or a reload of a page that shows an address.
    pub fn step(&self, step: impl FnOnce(&ICoreWebView2) -> windows::core::Result<()>) {
        if let (Kind::Web { navigation, .. }, Some(core)) = (&self.kind, self.core()) {
            // No load waits for it (a load's generation is never 0).
            navigation.expect(0);
            let _ = step(core);
        }
    }

    /// Take the page away. A page of the UI that is still starting ends as soon as it runs: Dioxus cannot lose a
    /// window before its page has reported in.
    pub fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        match &self.kind {
            Kind::App { desktop } => {
                let child = self.child.get();
                if !child.is_invalid() {
                    // SAFETY: a window of this thread, or a dead handle.
                    let _ = unsafe { ShowWindow(child, SW_HIDE) };
                }
                if let Some(desktop) = desktop.borrow().as_ref().and_then(|d| d.upgrade()) {
                    desktop.close();
                }
            }
            // Dropped, which closes it and its child window.
            Kind::Web { view, .. } => drop(view.borrow_mut().take()),
        }
    }

    /// Whether nothing of a closed page is left.
    pub fn is_gone(&self) -> bool {
        let child = self.child.get();
        // SAFETY: any handle may be asked about.
        self.closed.get() && (child.is_invalid() || !unsafe { IsWindow(Some(child)) }.as_bool())
    }

    /// The web view exists: keep it at hand and hook up what both kinds of page need.
    fn attach(&self, shared: &Arc<Shared>, view: &WebView) -> windows::core::Result<()> {
        let controller = view.controller();
        let core = view.webview();
        if let Some(scale) = self.scale {
            let controller = controller.cast::<ICoreWebView2Controller3>()?;
            // SAFETY: calls on a live object of this thread.
            unsafe {
                controller.SetShouldDetectMonitorScaleChanges(false)?;
                controller.SetRasterizationScale(scale)?;
            }
        }
        com::watch_page(shared, self.window, &controller, &core)?;
        let _ = self.controller.set(controller);
        let _ = self.core.set(core);
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// PlayOut's own UI
// ---------------------------------------------------------------------------------------------------------------

/// What the root component of a page finds its page by.
#[derive(Clone)]
struct PageLink {
    page: Rc<Page>,
    shared: Arc<Shared>,
}

/// The root of a page of the UI: `playout_ui::entry::Root`, and word to the host that it runs and that it is drawn.
#[component]
fn PageRoot() -> Element {
    let link = use_hook(consume_context::<PageLink>);
    let ended = {
        let link = link.clone();
        use_hook(move || app_page_started(&link))
    };
    use_effect(move || {
        let link = link.clone();
        spawn(async move {
            // The page answers after it applied what was rendered before the question.
            let drawn = async { document::eval("return 1").await };
            let _ = tokio::time::timeout(FIRST_RENDER_WAIT, drawn).await;
            ui::with_ui(|ui| ui.app_page_ready(&link.page));
        });
    });
    if ended {
        return rsx! {};
    }
    rsx! {
        playout_ui::entry::Root {}
    }
}

/// The page's web view runs. `true`: nobody wants the page any more, and it is closing.
fn app_page_started(link: &PageLink) -> bool {
    let context: DesktopContext = dioxus::desktop::window();
    let page = &link.page;
    if page.closed.get() {
        context.close();
        return true;
    }
    if let Kind::App { desktop } = &page.kind {
        *desktop.borrow_mut() = Some(Rc::downgrade(&context));
    }
    let attached = page
        .attach(&link.shared, &context.webview)
        .and_then(|()| com::allow_permissions(&context.webview.webview()));
    if let Err(err) = attached {
        log::warn!("the page's web view could not be hooked up: {err}");
    }
    false
}

/// Answer a request to one of PlayOut's schemes (`media://`, `playout-music://`).
fn answer(
    shared: Arc<Shared>,
    request: wry::http::Request<Vec<u8>>,
    responder: wry::RequestAsyncResponder,
) {
    let request = ProtocolRequest {
        method: request.method().to_string(),
        url: request.uri().to_string(),
        headers: request
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
    };
    let runtime = shared.runtime.clone();
    runtime.spawn(async move {
        // A handler that panics fails its request only.
        let found = catch_panic_async(shared.state.handle_protocol(request)).await;
        let response = found
            .unwrap_or_else(|panic| {
                log::error!("a page request failed: {}", panic_text(&*panic));
                None
            })
            .unwrap_or_else(ProtocolResponse::not_found);
        let mut builder = wry::http::Response::builder().status(response.status);
        for (name, value) in &response.headers {
            builder = builder.header(name, value);
        }
        // The UI's document and the scheme are two origins to the web view (`http://dioxus.index.html`,
        // `http://media.<host>`); Electron let the app's page fetch both. Only the UI's own pages have the schemes.
        if response.header("Access-Control-Allow-Origin").is_none() {
            builder = builder.header("Access-Control-Allow-Origin", "*");
        }
        let failed = |status: u16| {
            let mut response = wry::http::Response::new(Vec::new());
            *response.status_mut() = wry::http::StatusCode::from_u16(status).unwrap_or_default();
            response
        };
        let answer = match response.body.into_bytes().await {
            Ok(body) => builder.body(body).unwrap_or_else(|_| failed(500)),
            Err(_) => failed(404),
        };
        responder.respond(answer);
    });
}

/// The settings every Dioxus window of this program shares with the others.
pub fn common_config(host: &DesktopHost, config: Config) -> Config {
    config
        .with_data_directory(host.web_data_dir())
        .with_windows_browser_args(browser_arguments(host.shared()))
}

pub struct AppPageOptions<'a> {
    pub window: WindowId,
    pub generation: u64,
    pub shell: HWND,
    pub size: (i32, i32),
    /// The page's address: the app's own, with the query the UI reads.
    pub url: &'a str,
    pub transparent: bool,
    pub scale: Option<f64>,
}

/// Start a page of the UI in the shell, hidden. [`Ui::app_page_ready`] hears when it is drawn.
pub fn open_app(ui: &Ui, options: AppPageOptions<'_>) -> Option<Rc<Page>> {
    let root = ui.root()?;
    let shared = &ui.shared;
    let page = Rc::new(Page {
        window: options.window,
        generation: options.generation,
        url: options.url.to_string(),
        child: Cell::new(HWND::default()),
        kind: Kind::App {
            desktop: RefCell::new(None),
        },
        controller: OnceCell::new(),
        core: OnceCell::new(),
        scale: options.scale,
        closed: Cell::new(false),
    });

    let hub = EventHub::new();
    shared.update(options.window, |w| w.events = Some(hub.clone()));
    let search = options
        .url
        .find('?')
        .map(|at| &options.url[at..])
        .unwrap_or("");
    let api = WindowApi::new(shared.runtime.clone(), options.url.to_string(), hub);
    let window_boot = WindowBoot::new(Arc::new(api), search);

    let (width, height) = options.size;
    let builder = WindowBuilder::new()
        .with_title(boot::WINDOW_TITLE)
        .with_parent_window(options.shell.0 as isize)
        .with_decorations(false)
        // Else tao keeps room for a shadow around the page.
        .with_undecorated_shadow(false)
        .with_resizable(false)
        // Hidden: Dioxus then applies each change at once instead of at the next animation frame, which a page that
        // is out of sight may never get.
        .with_visible(false)
        .with_focused(false)
        .with_transparent(options.transparent)
        .with_position(PhysicalPosition::new(0, 0))
        .with_inner_size(PhysicalSize::new(width.max(1), height.max(1)));

    let made = page.clone();
    let mut config = common_config(&ui.host, boot::desktop_config(&window_boot))
        .with_window(builder)
        // The page's own `drop` listeners see a dropped file and refuse it; Dioxus' handler would hide it from them.
        .with_disable_drag_drop_handler(true)
        .with_on_window(move |window, _| made.child.set(HWND(window.hwnd() as _)));
    for scheme in shared.state.schemes() {
        let shared = shared.clone();
        config = config
            .with_asynchronous_custom_protocol(scheme.scheme, move |_, request, responder| {
                answer(shared.clone(), request, responder)
            });
    }
    let dom = boot::virtual_dom(PageRoot, window_boot).with_root_context(PageLink {
        page: page.clone(),
        shared: shared.clone(),
    });
    drop(root.new_window(dom, config));
    Some(page)
}

// ---------------------------------------------------------------------------------------------------------------
// Addresses
// ---------------------------------------------------------------------------------------------------------------

pub struct WebPageOptions<'a> {
    pub window: WindowId,
    pub generation: u64,
    pub shell: HWND,
    pub size: (i32, i32),
    pub preferences: &'a WebPreferences,
    pub background: (u8, u8, u8, u8),
    pub scale: Option<f64>,
    /// Report the user's clicks and keys (the in-app web viewer).
    pub gestures: bool,
    /// The web view that asked for this one (a pop-up shares its session, and its opener can reach it).
    pub opener: Option<&'a ICoreWebView2>,
}

/// Make an empty web view in the shell, hidden until its first document commits.
pub fn open_web(ui: &Ui, options: WebPageOptions<'_>) -> anyhow::Result<Rc<Page>> {
    let shared = &ui.shared;
    let partition = options.preferences.partition.as_deref();
    let folder = partition.and_then(|p| ui.host.partition_data_dir(p));
    // A partition without `persist:` is kept in memory only.
    let in_memory = partition.is_some() && folder.is_none();
    let mut context = WebContext::new(Some(folder.unwrap_or_else(|| ui.host.web_data_dir())));
    let (width, height) = options.size;
    let mut builder = WebViewBuilder::new_with_web_context(&mut context)
        .with_incognito(in_memory)
        .with_additional_browser_args(browser_arguments(shared))
        .with_visible(false)
        .with_focused(false)
        .with_devtools(options.preferences.dev_tools && cfg!(debug_assertions))
        .with_default_context_menus(false)
        .with_browser_accelerator_keys(false)
        .with_background_color(options.background)
        .with_bounds(wry::Rect {
            position: wry::dpi::PhysicalPosition::new(0, 0).into(),
            size: wry::dpi::PhysicalSize::new(width, height).into(),
        });
    if let Some(user_agent) = &options.preferences.user_agent {
        builder = builder.with_user_agent(user_agent);
    }
    if let Some(opener) = options.opener {
        // SAFETY: a call on a live object of this thread.
        let environment = unsafe { opener.cast::<ICoreWebView2_2>()?.Environment()? };
        builder = builder.with_environment(environment);
    }
    let view = builder.build_as_child(&Win32Parent(options.shell.0 as isize))?;

    let mut child = HWND::default();
    // SAFETY: a call on a live object of this thread.
    unsafe { view.controller().ParentWindow(&mut child)? };
    let navigation = Rc::new(Navigation::default());
    let page = Rc::new(Page {
        window: options.window,
        generation: options.generation,
        url: String::new(),
        child: Cell::new(child),
        kind: Kind::Web {
            view: RefCell::new(None),
            _context: context,
            navigation: navigation.clone(),
        },
        controller: OnceCell::new(),
        core: OnceCell::new(),
        scale: options.scale,
        closed: Cell::new(false),
    });
    page.attach(shared, &view)?;
    let core = view.webview();
    // Weak: the web view's handlers must not keep the page, which keeps the web view.
    let (window, shown) = (options.window, Rc::downgrade(&page));
    com::watch_navigation(
        shared,
        options.window,
        &core,
        options.preferences,
        &navigation,
        move || {
            if let Some(page) = shown.upgrade() {
                ui::with_ui(|ui| ui.reveal_page(window, &page));
            }
        },
    )?;
    if options.gestures {
        let token = format!("{:016x}", rand_token());
        com::watch_gestures(shared, options.window, &core, &token)?;
    }
    if let Kind::Web { view: slot, .. } = &page.kind {
        *slot.borrow_mut() = Some(view);
    }
    Ok(page)
}

/// A number a page cannot guess.
fn rand_token() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    // Seeded by the system's random source for every `RandomState`.
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// Tell what a window's first page event sequence is for a page of the UI (`loadFile`).
pub fn announce_start(shared: &Shared, window: WindowId, url: &str) {
    let was_loading = shared.update(window, |w| std::mem::replace(&mut w.loading, true));
    if was_loading == Some(false) {
        shared.emit(window, WindowEvent::DidStartLoading);
    }
    shared.emit(
        window,
        WindowEvent::DidStartNavigation {
            url: url.to_string(),
            is_main_frame: true,
            is_same_document: false,
        },
    );
}
