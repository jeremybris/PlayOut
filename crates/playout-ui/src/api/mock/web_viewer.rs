//! The in-app web viewer in the mock (the core's web_viewer): no web page is loaded in the preview. Opening a link
//! reports the address it would show, with a made-up history so Back / Forward can be tried; the UI's viewer draws a
//! placeholder panel where the page would be.

use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::api::ApiResult;
use playout_shared::types::PlayOutEvent;
use playout_shared::web_viewer::{
    steam_link_url, SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState,
    CLOSED_WEB_VIEWER,
};
use url::Url;

use super::emitter::MockEmitter;
use super::MockLog;

fn title_of(kind: SteamLinkKind) -> &'static str {
    match kind {
        SteamLinkKind::Store => "Steam Store",
        SteamLinkKind::Workshop => "Steam Workshop",
        SteamLinkKind::Pcgamingwiki => "PCGamingWiki",
        SteamLinkKind::Guides => "Steam Guides",
    }
}

fn host_of(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

struct Viewer {
    history: Vec<String>,
    /// The page of `history` shown; `None`: closed (TS -1).
    at: Option<usize>,
    kind: Option<SteamLinkKind>,
    state: WebViewerState,
}

struct Inner {
    emitter: MockEmitter,
    log: Option<MockLog>,
    viewer: Mutex<Viewer>,
}

/// The web viewer's part of the API: the mock API's methods of the same names pass on to these.
#[derive(Clone)]
pub struct WebViewerApi {
    inner: Arc<Inner>,
}

/// What [`create_web_viewer_mock`] returns.
#[derive(Clone)]
pub struct WebViewerMock {
    pub api: WebViewerApi,
}

pub fn create_web_viewer_mock(emitter: MockEmitter, log: Option<MockLog>) -> WebViewerMock {
    WebViewerMock {
        api: WebViewerApi {
            inner: Arc::new(Inner {
                emitter,
                log,
                viewer: Mutex::new(Viewer {
                    history: Vec::new(),
                    at: None,
                    kind: None,
                    state: CLOSED_WEB_VIEWER,
                }),
            }),
        },
    }
}

impl WebViewerMock {
    pub fn state(&self) -> WebViewerState {
        self.api.inner.viewer.lock().state.clone()
    }
}

impl WebViewerApi {
    fn log(&self, line: &str) {
        if let Some(log) = &self.inner.log {
            log(line);
        }
    }

    fn publish(&self) -> WebViewerState {
        let state = {
            let mut viewer = self.inner.viewer.lock();
            let page = viewer
                .at
                .and_then(|at| viewer.history.get(at).map(|url| (at, url.clone())));
            viewer.state = match page {
                Some((at, url)) => WebViewerState {
                    open: true,
                    kind: viewer.kind,
                    title: viewer.kind.map(|kind| title_of(kind).to_string()),
                    host: Some(host_of(&url)),
                    url: Some(url),
                    can_go_back: at > 0,
                    can_go_forward: at + 1 < viewer.history.len(),
                    loading: false,
                    failed: None,
                    held: None,
                },
                None => CLOSED_WEB_VIEWER,
            };
            viewer.state.clone()
        };
        self.inner
            .emitter
            .emit(PlayOutEvent::WebViewerState(state.clone()));
        state
    }

    pub async fn open_web_viewer(
        &self,
        kind: SteamLinkKind,
        app_id: i64,
    ) -> ApiResult<WebViewerState> {
        let url = steam_link_url(kind, app_id)?;
        {
            let mut viewer = self.inner.viewer.lock();
            viewer.kind = Some(kind);
            // A second page in the history, so Back can be tried in the preview.
            viewer.history = vec![url.clone(), format!("{url}#more")];
            viewer.at = Some(0);
        }
        self.log(&format!("openWebViewer({kind}, {app_id}) -> {url}"));
        Ok(self.publish())
    }

    pub async fn close_web_viewer(&self) -> ApiResult<()> {
        {
            let mut viewer = self.inner.viewer.lock();
            if viewer.at.is_none() {
                return Ok(());
            }
            viewer.history.clear();
            viewer.at = None;
            viewer.kind = None;
        }
        self.publish();
        Ok(())
    }

    pub async fn web_viewer_action(&self, action: WebViewerAction) -> ApiResult<()> {
        let external = {
            let mut viewer = self.inner.viewer.lock();
            let Some(at) = viewer.at else {
                return Ok(());
            };
            match action {
                WebViewerAction::Back if at > 0 => viewer.at = Some(at - 1),
                WebViewerAction::Forward if at + 1 < viewer.history.len() => {
                    viewer.at = Some(at + 1)
                }
                _ => {}
            }
            (action == WebViewerAction::External).then(|| viewer.history[at].clone())
        };
        if let Some(url) = external {
            self.log(&format!("webViewer: open {url} in the browser"));
        }
        self.publish();
        Ok(())
    }

    pub async fn scroll_web_viewer(&self, delta_y: f64) -> ApiResult<()> {
        self.log(&format!("scrollWebViewer({delta_y})"));
        Ok(())
    }

    /// Nothing to place in the preview.
    pub async fn set_web_viewer_bounds(&self, _bounds: WebViewerBounds) -> ApiResult<()> {
        Ok(())
    }

    pub async fn set_web_viewer_visible(&self, visible: bool) -> ApiResult<()> {
        self.log(&format!("setWebViewerVisible({visible})"));
        Ok(())
    }
}
