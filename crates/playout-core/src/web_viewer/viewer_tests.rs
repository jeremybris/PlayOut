// PORT-NOTE: the TypeScript faked `ViewerElectron` and its `WebContents`; here `FakeHost` is that fake (its windows
// keep a history, its guards say whether a navigation was stopped). `openExternal` and `loadURL` run as tasks nobody
// waits for, so a test calls `settle` before it looks at them.
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::web_viewer::{
    SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerHeld, WebViewerState,
};

use super::viewer::{
    create_web_viewer, WebViewer, WebViewerDeps, GESTURE_WINDOW_MS, OUTSIDE_THROTTLE_MS,
    WEB_VIEWER_PARTITION,
};
use crate::host::testing::{FakeHost, FakeWindow};
use crate::host::{
    AppHost, Bounds, BrowserWindow, NavigationRequest, WindowEvent, WindowId, WindowKind,
    WindowOptions,
};
use crate::logger::Logger;

struct Fixture {
    viewer: WebViewer,
    host: Arc<FakeHost>,
    main: BrowserWindow,
    states: Arc<Mutex<Vec<WebViewerState>>>,
    /// The fake clock (ms).
    clock: Arc<AtomicI64>,
}

fn setup() -> Fixture {
    let host = FakeHost::new();
    host.set_zoom_factor(1.5);
    let main = BrowserWindow::create(
        &host.as_host(),
        WindowOptions {
            label: "main".to_string(),
            show: false,
            ..WindowOptions::default()
        },
    )
    .expect("main window");
    let clock = Arc::new(AtomicI64::new(100_000));
    let states = Arc::new(Mutex::new(Vec::new()));
    let viewer = create_web_viewer(WebViewerDeps {
        window: {
            let main = main.clone();
            Arc::new(move || Some(main.clone()))
        },
        emit: {
            let states = states.clone();
            Arc::new(move |state| states.lock().push(state))
        },
        log: Logger::silent(),
        electron: Some(host.as_host()),
        now: {
            let clock = clock.clone();
            Some(Arc::new(move || clock.load(Ordering::SeqCst)))
        },
    });
    Fixture {
        viewer,
        host,
        main,
        states,
        clock,
    }
}

/// Let the tasks the viewer started run.
async fn settle() {
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

impl Fixture {
    /// Open a link of app 620 and let it load; the page's id.
    async fn open(&self, kind: SteamLinkKind) -> WindowId {
        self.viewer.open(kind, 620).await.expect("opened");
        settle().await;
        self.views().last().expect("a view").id
    }

    /// Every view made so far (closed ones too), oldest first.
    fn views(&self) -> Vec<FakeWindow> {
        self.host
            .windows()
            .into_iter()
            .filter(|w| w.options.kind == WindowKind::ChildView)
            .collect()
    }

    fn url(&self, page: WindowId) -> String {
        self.host.window(page).expect("page").url
    }

    /// The addresses handed to the default browser.
    async fn opened_outside(&self) -> Vec<String> {
        settle().await;
        self.host.calls_of("open_external")
    }

    /// The page asks for a new window: always denied.
    async fn popup(&self, page: WindowId, url: &str) {
        assert_eq!(self.host.open_window(page, url), None);
        settle().await;
    }

    fn download(&self, page: WindowId, url: &str) {
        self.host.emit_window(
            page,
            WindowEvent::DownloadRequested {
                url: url.to_string(),
            },
        );
    }

    fn last(&self) -> WebViewerState {
        self.states.lock().last().cloned().expect("a state")
    }

    fn held_host(&self) -> Option<String> {
        self.last().held.map(|held| held.host)
    }
}

// describe('createWebViewer')

#[tokio::test]
async fn opens_the_link_in_a_view_on_its_own_partition_placed_by_the_zoom_factor() {
    let f = setup();
    f.viewer.set_bounds(WebViewerBounds {
        x: 10.0,
        y: 20.0,
        width: 100.0,
        height: 50.0,
    });
    let state = f
        .viewer
        .open(SteamLinkKind::Workshop, 620)
        .await
        .expect("opened");
    settle().await;
    let views = f.views();
    assert_eq!(views.len(), 1);
    assert_eq!(
        f.host.calls_of("load"),
        ["web-viewer https://steamcommunity.com/app/620/workshop/"]
    );
    let options = &views[0].options;
    assert_eq!(options.parent, Some(f.main.id()));
    let preferences = &options.web_preferences;
    assert_eq!(preferences.partition.as_deref(), Some(WEB_VIEWER_PARTITION));
    assert!(preferences.deny_permissions && preferences.block_downloads);
    assert!(!preferences.dev_tools);
    assert_eq!(views[0].bounds, Bounds::new(15, 30, 150, 75));
    assert!(views[0].visible);
    assert!(state.open);
    assert_eq!(state.kind, Some(SteamLinkKind::Workshop));
    assert_eq!(state.host.as_deref(), Some("steamcommunity.com"));
    assert!(f.last().open);
}

#[tokio::test]
async fn keeps_navigations_on_the_allowed_sites_and_sends_others_to_the_default_browser() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    assert!(f
        .host
        .navigate(page, "https://steamcommunity.com/app/620/guides/"));
    f.host.click(page);
    assert!(!f
        .host
        .navigate(page, "https://steamcommunity.com.evil.com/"));
    assert_eq!(
        f.opened_outside().await,
        ["https://steamcommunity.com.evil.com/"]
    );
    assert!(!f.host.redirect(page, "javascript:alert(1)"));
    assert_eq!(f.opened_outside().await.len(), 1);
}

#[tokio::test]
async fn never_opens_a_pop_up_allowed_links_load_in_the_view_others_go_outside_the_rest_nowhere() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.popup(page, "https://www.pcgamingwiki.com/wiki/Portal_2")
        .await;
    assert_eq!(
        f.host.calls_of("load").last().map(String::as_str),
        Some("web-viewer https://www.pcgamingwiki.com/wiki/Portal_2")
    );
    f.host.click(page);
    f.popup(page, "https://example.com/").await;
    assert_eq!(f.opened_outside().await, ["https://example.com/"]);
    f.popup(page, "data:text/html,hi").await;
    assert_eq!(f.opened_outside().await.len(), 1);
}

#[tokio::test]
async fn sends_downloads_to_the_default_browser_http_s_only() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.host.click(page);
    f.download(page, "https://cdn.example.com/file.zip");
    f.download(page, "file:///C:/x");
    assert_eq!(
        f.opened_outside().await,
        ["https://cdn.example.com/file.zip"]
    );
}

#[tokio::test]
async fn goes_back_forward_reloads_scrolls_and_opens_the_page_outside() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.popup(page, "https://store.steampowered.com/news/app/620")
        .await;
    f.viewer.action(WebViewerAction::Back).await;
    assert_eq!(f.url(page), "https://store.steampowered.com/app/620/");
    f.viewer.action(WebViewerAction::Forward).await;
    assert_eq!(f.url(page), "https://store.steampowered.com/news/app/620");
    f.viewer.action(WebViewerAction::Reload).await;
    assert_eq!(f.host.calls_of("reload"), ["web-viewer"]);
    f.viewer.action(WebViewerAction::External).await;
    assert_eq!(
        f.opened_outside().await,
        ["https://store.steampowered.com/news/app/620"]
    );
    f.viewer.scroll(240.6).await;
    f.viewer.scroll(0.0).await;
    assert_eq!(
        f.host.window(page).expect("page").scripts,
        ["window.scrollBy({ top: 241, left: 0, behavior: 'smooth' })"]
    );
}

#[tokio::test]
async fn escape_in_the_page_goes_back_then_closes_closing_detaches_and_tells_the_renderer() {
    let f = setup();
    let page = f.open(SteamLinkKind::Guides).await;
    f.popup(
        page,
        "https://steamcommunity.com/sharedfiles/filedetails/?id=1",
    )
    .await;
    assert!(f.host.press_key(page, "Escape"));
    assert_eq!(f.url(page), "https://steamcommunity.com/app/620/guides/");
    f.host.press_key(page, "Escape");
    // Destroying a child view takes it off its window and closes its page.
    assert_eq!(f.host.calls_of("destroy"), ["web-viewer"]);
    assert!(f.host.window(page).expect("page").destroyed);
    assert!(!f.last().open);
    assert!(!f.viewer.state().open);
}

#[tokio::test]
async fn replaces_an_open_page_without_reporting_it_closed() {
    let f = setup();
    let first = f.open(SteamLinkKind::Store).await;
    f.open(SteamLinkKind::Guides).await;
    assert!(f.host.window(first).expect("page").destroyed);
    assert!(f.states.lock().iter().all(|s| s.open));
    // Events of the replaced page are ignored.
    let before = f.states.lock().len();
    f.host.emit_window(first, WindowEvent::DidStopLoading);
    assert_eq!(f.states.lock().len(), before);
}

// PORT-NOTE: not in the TypeScript: WebView2 knows whether the page can go back only after it reported the navigation.
#[tokio::test]
async fn tells_the_renderer_when_back_and_forward_change_after_a_navigation() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.popup(page, "https://store.steampowered.com/news/app/620")
        .await;
    f.states.lock().clear();
    f.host.emit_window(page, WindowEvent::HistoryChanged);
    assert_eq!(f.states.lock().len(), 1);
    assert!(f.last().can_go_back);
    assert!(!f.last().can_go_forward);
}

#[tokio::test]
async fn reports_a_page_that_failed_to_load() {
    let f = setup();
    let page = f.open(SteamLinkKind::Pcgamingwiki).await;
    f.host.emit_window(
        page,
        WindowEvent::DidFailLoad {
            error_code: -106,
            error_description: "ERR_INTERNET_DISCONNECTED".to_string(),
            url: "x".to_string(),
            is_main_frame: true,
        },
    );
    let last = f.last();
    assert!(last.open);
    assert_eq!(last.failed, Some(true));
}

#[tokio::test]
async fn lets_an_iframes_redirects_load_and_never_opens_them_outside() {
    let f = setup();
    let page = f.open(SteamLinkKind::Pcgamingwiki).await;
    f.host.click(page);
    // PORT-NOTE: Electron said "not the main frame" in two ways (the details object and an older positional flag);
    // the host has one.
    for url in [
        "https://ads.example.com/landing",
        "https://tracker.example.com/",
    ] {
        assert!(f.host.state().navigation_requested(
            page,
            &NavigationRequest {
                url: url.to_string(),
                is_main_frame: false,
                is_redirect: true,
            }
        ));
    }
    assert!(f.opened_outside().await.is_empty());
    // A main-frame redirect elsewhere is still stopped (and opened outside after the click).
    assert!(!f.host.redirect(page, "https://example.com/"));
    assert_eq!(f.opened_outside().await, ["https://example.com/"]);
}

#[tokio::test]
async fn never_opens_the_default_browser_by_itself_a_scripts_pop_up_navigation_or_download_is_held()
{
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    // No click in the page: window.open, location.href = ... and an automatic download.
    f.popup(page, "https://popup.example.com/").await;
    assert!(!f.host.navigate(page, "https://nav.example.com/"));
    f.download(page, "https://cdn.example.com/x.exe");
    assert!(f.opened_outside().await.is_empty());
    // The last one is offered in the bar; the user opens it (or drops it) from PlayOut's own buttons.
    assert_eq!(
        f.last().held,
        Some(WebViewerHeld {
            url: "https://cdn.example.com/x.exe".to_string(),
            host: "cdn.example.com".to_string(),
        })
    );
    f.viewer.action(WebViewerAction::OpenLink).await;
    assert_eq!(f.opened_outside().await, ["https://cdn.example.com/x.exe"]);
    assert_eq!(f.last().held, None);
    f.popup(page, "https://popup.example.com/").await;
    assert_eq!(f.held_host().as_deref(), Some("popup.example.com"));
    f.viewer.action(WebViewerAction::DismissLink).await;
    assert_eq!(f.last().held, None);
    assert_eq!(f.opened_outside().await.len(), 1);
}

#[tokio::test]
async fn opens_one_page_per_click_at_most_one_every_few_seconds_and_not_long_after_the_click() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.host.click(page);
    f.popup(page, "https://a.example.com/").await;
    // The same click cannot open a second one.
    f.popup(page, "https://b.example.com/").await;
    assert_eq!(f.opened_outside().await, ["https://a.example.com/"]);
    assert_eq!(f.held_host().as_deref(), Some("b.example.com"));
    // A new click right away: still within the throttle.
    f.clock.fetch_add(500, Ordering::SeqCst);
    f.host.click(page);
    f.popup(page, "https://c.example.com/").await;
    assert_eq!(f.opened_outside().await.len(), 1);
    // Later, a click long ago does not count.
    f.clock.fetch_add(OUTSIDE_THROTTLE_MS, Ordering::SeqCst);
    f.host.click(page);
    f.clock.fetch_add(GESTURE_WINDOW_MS + 1, Ordering::SeqCst);
    f.popup(page, "https://d.example.com/").await;
    assert_eq!(f.opened_outside().await.len(), 1);
    // A key press in the page counts like a click.
    assert!(!f.host.press_key(page, "Enter"));
    f.popup(page, "https://e.example.com/").await;
    assert_eq!(
        f.opened_outside().await.last().map(String::as_str),
        Some("https://e.example.com/")
    );
}

#[tokio::test]
async fn hands_the_default_browser_the_checked_canonical_address() {
    let f = setup();
    let page = f.open(SteamLinkKind::Store).await;
    f.host.click(page);
    f.popup(page, "HTTPS://Example.COM/a b").await;
    assert_eq!(f.opened_outside().await, ["https://example.com/a%20b"]);
}

#[tokio::test]
async fn hides_the_page_while_playout_shows_something_over_it_and_gives_the_window_the_keyboard() {
    let f = setup();
    f.viewer.set_visible(false);
    let page = f.open(SteamLinkKind::Store).await;
    let visible = || f.host.window(page).expect("page").visible;
    assert!(!visible());
    f.viewer.set_visible(true);
    assert!(visible());
    f.host.take_calls();
    f.viewer.set_visible(false);
    assert!(!visible());
    assert_eq!(f.host.calls_of("focus_page"), ["main"]);
}

#[tokio::test]
async fn refuses_an_address_it_did_not_build() {
    let f = setup();
    assert!(f.viewer.open(SteamLinkKind::Store, -1).await.is_err());
}

// Not in the TypeScript: what the port does differently.

#[tokio::test]
async fn a_page_is_loading_from_the_moment_it_is_opened() {
    let f = setup();
    let state = f
        .viewer
        .open(SteamLinkKind::Store, 620)
        .await
        .expect("opened");
    // The host has not started the load yet.
    assert!(f.host.calls_of("load").is_empty());
    assert!(state.loading);
    settle().await;
    assert_eq!(f.host.calls_of("load").len(), 1);
    assert!(!f.last().loading);
}

#[tokio::test]
async fn a_view_that_cannot_be_made_leaves_the_viewer_closed() {
    let f = setup();
    let first = f.open(SteamLinkKind::Store).await;
    f.host.fail("create_window");
    assert!(f.viewer.open(SteamLinkKind::Guides, 620).await.is_err());
    assert!(f.host.window(first).expect("page").destroyed);
    assert!(!f.last().open);
    assert!(!f.viewer.state().open);
}
