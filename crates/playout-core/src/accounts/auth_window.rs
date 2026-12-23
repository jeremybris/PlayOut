// The store sign-in window (docs/ARCHITECTURE.md §4.8 "Auth window"): a modal child window of the main window
// on the store's own `persist:account-<source>` partition, with no access to PlayOut's API, its own window-open
// handler (same-site popups for 2FA only) and capture through navigation events, the partition's request filter
// and read-only `execute_javascript` of documents the store rendered. Main-frame navigations and popups are
// limited to the page's `allowed_sites` (the store's own domains), in the window and in every popup it allowed;
// popups close with the window. The same code drives the hidden loader the importers use to re-mint
// cookie-session credentials. The window system is reached through `crate::host` only, so the module's pure
// helpers and the importers' tests run without one.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::StoreSourceId;
use tokio::sync::oneshot;

use crate::host::{
    host, BrowserWindow, NavigationRequest, RequestDetails, Size, Unsubscribe, WebPreferences,
    WindowEvent, WindowOpenDecision, WindowOptions,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::scrapers::http::redact_url;

use super::api::t_store;
use super::types::{
    describe_error, AuthPage, AuthPageContext, AuthRequestDetails, AuthValue, AuthWindow,
};

pub const AUTH_WINDOW_SIZE: Size = Size {
    width: 600,
    height: 760,
};
pub const VISIBLE_TIMEOUT_MS: u64 = 10 * 60_000;
pub const HIDDEN_TIMEOUT_MS: u64 = 20_000;

pub fn partition_for(source: StoreSourceId) -> String {
    format!("persist:account-{}", source.as_str())
}

/// The registrable part of a host, roughly (last two labels; three for `co.uk`-style suffixes).
pub fn site_of(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str().unwrap_or("").to_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return Some(host);
    }
    let second_level = labels[labels.len() - 2];
    let keep = if matches!(second_level, "co" | "com" | "org" | "net" | "gov" | "ac") {
        3
    } else {
        2
    };
    Some(labels[labels.len() - keep..].join("."))
}

/// `/^https:/i.test(url)`.
fn is_https(url: &str) -> bool {
    url.get(..6)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https:"))
}

/// Whether the window may show `url`: https on one of the page's allowed sites (the store's own domains), or,
/// without an allow-list, any https site. `about:blank` is what a popup starts as and is always fine.
pub fn is_allowed_navigation(url: &str, allowed_sites: Option<&[String]>) -> bool {
    if url == "about:blank" {
        return true;
    }
    if !is_https(url) {
        return false;
    }
    let allowed_sites = match allowed_sites {
        Some(sites) if !sites.is_empty() => sites,
        _ => return true,
    };
    match site_of(url) {
        Some(site) => allowed_sites.iter().any(|s| s.to_lowercase() == site),
        None => false,
    }
}

/// Popups are allowed only on the store's own sites (2FA / consent flows): the page's allow-list when it has one,
/// else the site of the page that opened it or of the start URL; everything else is denied.
pub fn allow_popup(
    popup_url: &str,
    page_url: &str,
    start_url: &str,
    allowed_sites: Option<&[String]>,
) -> bool {
    if allowed_sites.is_some_and(|sites| !sites.is_empty()) {
        return is_allowed_navigation(popup_url, allowed_sites);
    }
    let target = match site_of(popup_url) {
        // An empty site is what JavaScript's `!target` rejects too.
        Some(target) if !target.is_empty() && is_https(popup_url) => target,
        _ => return false,
    };
    Some(&target) == site_of(page_url).as_ref() || Some(&target) == site_of(start_url).as_ref()
}

#[derive(Clone)]
pub struct AuthWindowDeps {
    /// The main window: parent of the modal sign-in window; re-focused when the sign-in window closes.
    pub parent: Arc<dyn Fn() -> Option<BrowserWindow> + Send + Sync>,
    pub log: Logger,
}

pub trait AuthWindows: Send + Sync {
    /// The visible sign-in window; `run` fails when another sign-in window is open.
    fn visible(&self, source: StoreSourceId, store_name: &str) -> Arc<dyn AuthWindow>;
    /// A hidden loader on the same partition (token re-mints, cookie-session reads).
    fn hidden(&self, source: StoreSourceId) -> Arc<dyn AuthWindow>;
    fn is_open(&self) -> bool;
    /// Close the open sign-in window (its `run` resolves `None`) and every hidden loader.
    fn close_all(&self);
    /// Close the hidden loaders of one store (sign-out: nothing may keep reading that partition).
    fn close_hidden(&self, source: StoreSourceId);
}

/// What the factory keeps: the open sign-in window and the hidden loaders.
struct Inner {
    deps: AuthWindowDeps,
    visible_open: Mutex<Option<Arc<Live>>>,
    hidden_open: Mutex<Vec<Arc<Live>>>,
}

/// One window that is open, with everything its `run` needs to end.
struct Live {
    source: StoreSourceId,
    win: BrowserWindow,
    visible: bool,
    page: AuthPage<AuthValue>,
    inner: Arc<Inner>,
    runtime: tokio::runtime::Handle,
    settled: AtomicBool,
    /// `ready-to-show` is heard once: a later one must not take the focus again.
    shown: AtomicBool,
    result: Mutex<Option<oneshot::Sender<Option<AuthValue>>>>,
    timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Popups the window-open handler allowed (2FA): guarded like the window and closed with it.
    children: Mutex<Vec<BrowserWindow>>,
    subscriptions: Mutex<Vec<Unsubscribe>>,
}

impl Live {
    fn log(&self) -> &Logger {
        &self.inner.deps.log
    }

    fn close(self: &Arc<Self>) {
        self.finish(None, "closed by PlayOut");
    }

    fn cleanup(self: &Arc<Self>) {
        if let Some(timer) = self.timer.lock().take() {
            timer.abort();
        }
        // The request listeners with them (`ses.webRequest.onBeforeRequest(null)`).
        let subscriptions: Vec<Unsubscribe> = std::mem::take(&mut *self.subscriptions.lock());
        for unsubscribe in subscriptions {
            unsubscribe();
        }
        if self.visible {
            let mut visible_open = self.inner.visible_open.lock();
            if visible_open
                .as_ref()
                .is_some_and(|live| Arc::ptr_eq(live, self))
            {
                *visible_open = None;
            }
        }
        self.inner
            .hidden_open
            .lock()
            .retain(|live| !Arc::ptr_eq(live, self));
        let children: Vec<BrowserWindow> = std::mem::take(&mut *self.children.lock());
        for child in children {
            if !child.is_destroyed() {
                child.destroy();
            }
        }
        if !self.win.is_destroyed() {
            self.win.destroy();
        }
        if self.visible {
            if let Some(main) = (self.inner.deps.parent)() {
                if !main.is_destroyed() {
                    main.focus();
                }
            }
        }
    }

    fn finish(self: &Arc<Self>, value: Option<AuthValue>, why: &str) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        self.log().info(format!(
            "{}: auth window {}",
            self.source,
            if value.is_none() {
                why
            } else {
                "captured a credential"
            }
        ));
        self.cleanup();
        if let Some(result) = self.result.lock().take() {
            let _ = result.send(value);
        }
    }

    fn consider(self: &Arc<Self>, value: Option<AuthValue>) {
        if value.is_some() {
            self.finish(value, "captured");
        }
    }

    fn is_settled(&self) -> bool {
        self.settled.load(Ordering::SeqCst)
    }

    fn navigated(self: &Arc<Self>, url: &str, loaded: bool) {
        if self.is_settled() {
            return;
        }
        let Some(on_navigate) = self.page.on_navigate.clone() else {
            return;
        };
        self.log().debug(format!(
            "{}: {} {}",
            self.source,
            if loaded { "loaded" } else { "navigating" },
            redact_url(url)
        ));
        let win = self.win.clone();
        let ctx = AuthPageContext::new(
            url,
            loaded,
            Arc::new(move |script: String| {
                let win = win.clone();
                async move {
                    if win.is_destroyed() {
                        anyhow::bail!("window closed");
                    }
                    win.execute_javascript(&script).await
                }
                .boxed()
            }),
        );
        let live = self.clone();
        // The event may arrive on the host's own thread: the callback runs on the runtime `run` was called on.
        self.runtime.spawn(async move {
            match crate::main_process::caught(on_navigate(ctx)).await {
                Ok(value) => live.consider(value),
                Err(err) => live.log().warn(format!(
                    "{}: auth page callback failed: {}",
                    live.source,
                    describe_error(&err)
                )),
            }
        });
    }

    fn requested(self: &Arc<Self>, details: &RequestDetails) {
        if self.is_settled() {
            return;
        }
        let Some(on_request) = self.page.on_request.clone() else {
            return;
        };
        // `None`: onBeforeRequest. `Some`: onBeforeSendHeaders, the names lower-cased.
        let request_headers = details.request_headers.as_ref().map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.to_lowercase(), value.clone()))
                .collect::<IndexMap<String, String>>()
        });
        self.consider(on_request(&AuthRequestDetails {
            url: details.url.clone(),
            request_headers,
        }));
    }

    fn keep(&self, unsubscribe: Unsubscribe) {
        self.subscriptions.lock().push(unsubscribe);
    }

    /// Main-frame navigations stay on the store's sites: a footer link or a redirect chain leaving them is
    /// blocked, so the capture callbacks only ever see documents the store rendered (login CSRF guard).
    fn guard(self: &Arc<Self>, contents: &BrowserWindow, label: &'static str) {
        let is_main = contents == &self.win;

        let live = self.clone();
        self.keep(contents.on_navigation(move |request: &NavigationRequest| {
            // PORT-NOTE: Electron's `will-navigate` is main-frame only and `will-redirect` reports every frame;
            // the host reports both through one guard, so an iframe's own navigation is left alone here.
            if !request.is_redirect && !request.is_main_frame {
                return false;
            }
            // will-navigate too: a page that signs in by script (location.href = …) reaches its target this way,
            // and the capture must see the address even when the guard below blocks it (Epic's
            // localhost/launcher/authorized).
            if is_main {
                live.navigated(&request.url, false);
            }
            if is_allowed_navigation(&request.url, live.page.allowed_sites.as_deref()) {
                return false;
            }
            live.log().warn(format!(
                "{}: {label} navigation to {} blocked",
                live.source,
                redact_url(&request.url)
            ));
            true
        }));

        let live = self.clone();
        let opener = contents.clone();
        contents.set_window_open_handler(move |url: &str| {
            if allow_popup(
                url,
                &opener.url(),
                &live.page.url,
                live.page.allowed_sites.as_deref(),
            ) {
                // The host opens it as a child of the asking window, on the same partition, without a menu bar.
                return WindowOpenDecision::Allow;
            }
            live.log().warn(format!(
                "{}: popup to {} denied",
                live.source,
                redact_url(url)
            ));
            WindowOpenDecision::Deny
        });

        let live = self.clone();
        let contents_for_events = contents.clone();
        self.keep(contents.on(move |event: &WindowEvent| {
            if let WindowEvent::ChildWindowCreated { child } = event {
                if live.is_settled() {
                    return;
                }
                let child = BrowserWindow::from_id(contents_for_events.host(), *child);
                live.children.lock().push(child.clone());
                let owner = live.clone();
                let closed = child.clone();
                live.keep(child.on(move |event: &WindowEvent| match event {
                    WindowEvent::Closed => {
                        owner.children.lock().retain(|other| other != &closed);
                    }
                    // `session.webRequest` saw the whole partition, popups included; the host reports a request to
                    // the window that made it.
                    WindowEvent::Request(details) => owner.requested(details),
                    _ => {}
                }));
                live.guard(&child, "popup");
            }
        }));
    }

    fn listen(self: &Arc<Self>) {
        let live = self.clone();
        self.keep(self.win.on(move |event: &WindowEvent| match event {
            WindowEvent::DidRedirectNavigation { url, .. } => live.navigated(url, false),
            WindowEvent::DidNavigate { url } => live.navigated(url, false),
            WindowEvent::DidNavigateInPage { url, is_main_frame } => {
                if *is_main_frame {
                    live.navigated(url, true);
                }
            }
            WindowEvent::DidFinishLoad => live.navigated(&live.win.url(), true),
            WindowEvent::DidFailLoad {
                error_code,
                error_description,
                url,
                is_main_frame,
            } => {
                // -3 is ABORTED: the page itself navigated away before the previous load finished.
                if *is_main_frame && *error_code != -3 {
                    live.log().warn(format!(
                        "{}: {} failed to load ({error_code} {error_description})",
                        live.source,
                        redact_url(url)
                    ));
                }
            }
            WindowEvent::Request(details) => live.requested(details),
            WindowEvent::Closed => live.finish(None, "closed by the user"),
            WindowEvent::ReadyToShow => {
                if live.visible
                    && !live.shown.swap(true, Ordering::SeqCst)
                    && !live.is_settled()
                    && !live.win.is_destroyed()
                {
                    live.win.show();
                    live.win.focus();
                }
            }
            _ => {}
        }));
    }
}

struct RunOptions {
    visible: bool,
    title: Option<String>,
}

async fn run(
    inner: &Arc<Inner>,
    source: StoreSourceId,
    page: AuthPage<AuthValue>,
    options: RunOptions,
) -> anyhow::Result<Option<AuthValue>> {
    let partition = partition_for(source);
    let parent = if options.visible {
        (inner.deps.parent)()
    } else {
        None
    };
    let request_filter = page.request_filter.clone().unwrap_or_default();
    let host = host();
    let win = BrowserWindow::create(
        &host,
        WindowOptions {
            label: format!("auth:{source}"),
            width: Some(AUTH_WINDOW_SIZE.width),
            height: Some(AUTH_WINDOW_SIZE.height),
            show: false,
            parent: parent.as_ref().map(|p| p.id()),
            modal: parent.is_some(),
            always_on_top: parent.as_ref().is_some_and(|p| p.is_fullscreen()),
            auto_hide_menu_bar: true,
            title: options.title.unwrap_or_else(|| "PlayOut".to_string()),
            // The store sets its own title; the user should still see which account the window is for.
            lock_title: true,
            background_color: Some("#1f1f1f".to_string()),
            web_preferences: WebPreferences {
                partition: Some(partition),
                spellcheck: false,
                user_agent: page.user_agent.clone().filter(|ua| !ua.is_empty()),
                request_filter,
                ..WebPreferences::default()
            },
            ..WindowOptions::default()
        },
    )?;

    let timeout_ms = page.timeout_ms.unwrap_or(if options.visible {
        VISIBLE_TIMEOUT_MS
    } else {
        HIDDEN_TIMEOUT_MS
    });
    let url = page.url.clone();
    let (sender, receiver) = oneshot::channel();
    let live = Arc::new(Live {
        source,
        win: win.clone(),
        visible: options.visible,
        page,
        inner: inner.clone(),
        runtime: tokio::runtime::Handle::current(),
        settled: AtomicBool::new(false),
        shown: AtomicBool::new(false),
        result: Mutex::new(Some(sender)),
        timer: Mutex::new(None),
        children: Mutex::new(Vec::new()),
        subscriptions: Mutex::new(Vec::new()),
    });

    let timed = live.clone();
    *live.timer.lock() = Some(tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        // The timer ends here by itself: nothing left for `cleanup` to abort.
        timed.timer.lock().take();
        timed.finish(None, "timed out");
    }));

    live.listen();
    live.guard(&win, "main-frame");

    if options.visible {
        *inner.visible_open.lock() = Some(live.clone());
    } else {
        inner.hidden_open.lock().push(live.clone());
    }

    let loading = live.clone();
    tokio::spawn(crate::main_process::log_panic(
        live.log().clone(),
        async move {
            if let Err(err) = loading.win.load_url(&url).await {
                // The load fails for a failed main-frame load; the did-fail-load log above already said why.
                loading.log().debug(format!(
                    "{}: loadURL rejected: {}",
                    loading.source,
                    describe_error(&anyhow::Error::from(err))
                ));
            }
        },
    ));

    Ok(receiver.await.unwrap_or(None))
}

struct VisibleWindow {
    inner: Arc<Inner>,
    source: StoreSourceId,
    store_name: String,
}

#[async_trait]
impl AuthWindow for VisibleWindow {
    async fn run_erased(&self, page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>> {
        if self.inner.visible_open.lock().is_some() {
            anyhow::bail!(t_main("mainAccounts.signIn.windowOpen", None));
        }
        run(
            &self.inner,
            self.source,
            page,
            RunOptions {
                visible: true,
                title: Some(t_store("mainAccounts.signIn.title", &self.store_name)),
            },
        )
        .await
    }
}

struct HiddenWindow {
    inner: Arc<Inner>,
    source: StoreSourceId,
}

#[async_trait]
impl AuthWindow for HiddenWindow {
    async fn run_erased(&self, page: AuthPage<AuthValue>) -> anyhow::Result<Option<AuthValue>> {
        run(
            &self.inner,
            self.source,
            page,
            RunOptions {
                visible: false,
                title: None,
            },
        )
        .await
    }
}

struct AuthWindowsImpl {
    inner: Arc<Inner>,
}

impl AuthWindows for AuthWindowsImpl {
    fn visible(&self, source: StoreSourceId, store_name: &str) -> Arc<dyn AuthWindow> {
        Arc::new(VisibleWindow {
            inner: self.inner.clone(),
            source,
            store_name: store_name.to_string(),
        })
    }

    fn hidden(&self, source: StoreSourceId) -> Arc<dyn AuthWindow> {
        Arc::new(HiddenWindow {
            inner: self.inner.clone(),
            source,
        })
    }

    fn is_open(&self) -> bool {
        self.inner.visible_open.lock().is_some()
    }

    fn close_all(&self) {
        // Outside the locks: closing a window takes them.
        let visible = self.inner.visible_open.lock().clone();
        if let Some(live) = visible {
            live.close();
        }
        let hidden: Vec<Arc<Live>> = self.inner.hidden_open.lock().clone();
        for live in hidden {
            live.close();
        }
    }

    fn close_hidden(&self, source: StoreSourceId) {
        let hidden: Vec<Arc<Live>> = self.inner.hidden_open.lock().clone();
        for live in hidden {
            if live.source == source {
                live.close();
            }
        }
    }
}

pub fn create_auth_windows(deps: AuthWindowDeps) -> Arc<dyn AuthWindows> {
    Arc::new(AuthWindowsImpl {
        inner: Arc::new(Inner {
            deps,
            visible_open: Mutex::new(None),
            hidden_open: Mutex::new(Vec::new()),
        }),
    })
}
