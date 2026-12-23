// Port of src/main/ipc/web-viewer.test.ts.

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::api::PlayOutApi;
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};
use serde_json::json;

use crate::ipc::handlers::testing::{unfaked_services, Calls};
use crate::ipc::handlers::{
    create_handlers, ApiHandlers, AppServices, EnqueueRequest, MetadataApi, SteamTagsApi,
    WebViewerApi,
};

struct FakeWebViewer {
    calls: Calls,
}

#[async_trait]
impl WebViewerApi for FakeWebViewer {
    async fn open(&self, kind: SteamLinkKind, app_id: i64) -> anyhow::Result<WebViewerState> {
        self.calls.push(format!(
            "open {} {app_id}",
            serde_json::to_string(&kind).expect("json")
        ));
        Ok(serde_json::from_value(json!({
            "open": true,
            "canGoBack": false,
            "canGoForward": false,
            "loading": true
        }))?)
    }

    fn close(&self) {
        self.calls.push("close");
    }

    async fn action(&self, action: WebViewerAction) -> anyhow::Result<()> {
        self.calls.push(format!(
            "action {}",
            serde_json::to_string(&action).expect("json")
        ));
        Ok(())
    }

    async fn scroll(&self, delta_y: f64) -> anyhow::Result<()> {
        self.calls.push(format!("scroll {delta_y}"));
        Ok(())
    }

    fn set_bounds(&self, bounds: WebViewerBounds) {
        self.calls.push(format!(
            "setBounds {} {} {} {}",
            bounds.x, bounds.y, bounds.width, bounds.height
        ));
    }

    fn set_visible(&self, visible: bool) {
        self.calls.push(format!("setVisible {visible}"));
    }
}

struct FakeSteamTags {
    calls: Calls,
}

#[async_trait]
impl SteamTagsApi for FakeSteamTags {
    fn refreshed(&self, game_ids: &[String]) {
        self.calls.push(format!("refreshed {game_ids:?}"));
    }

    // Steam's answer; not known for 'steam:1' (the original's `mockResolvedValueOnce(null)`).
    async fn check_workshop(&self, game_id: &str) -> anyhow::Result<Option<bool>> {
        self.calls.push(format!("checkWorkshop {game_id}"));
        Ok((game_id != "steam:1").then_some(true))
    }
}

struct FakeMetadata {
    calls: Calls,
}

impl MetadataApi for FakeMetadata {
    fn enqueue(&self, game_ids: &[String], _options: EnqueueRequest) -> u32 {
        self.calls.push(format!("enqueue {game_ids:?}"));
        1
    }
}

struct Services {
    web_viewer: Calls,
    steam_tags: Calls,
    metadata: Calls,
    handlers: ApiHandlers,
}

fn services() -> Services {
    let web_viewer = Calls::default();
    let steam_tags = Calls::default();
    let metadata = Calls::default();
    let handlers = create_handlers(AppServices {
        web_viewer: Arc::new(FakeWebViewer {
            calls: web_viewer.clone(),
        }),
        steam_tags: Some(Arc::new(FakeSteamTags {
            calls: steam_tags.clone(),
        })),
        metadata: Arc::new(FakeMetadata {
            calls: metadata.clone(),
        }),
        ..unfaked_services()
    });
    Services {
        web_viewer,
        steam_tags,
        metadata,
        handlers,
    }
}

fn bounds(x: f64, y: f64, width: f64, height: f64) -> WebViewerBounds {
    WebViewerBounds {
        x,
        y,
        width,
        height,
    }
}

#[tokio::test]
async fn open_a_known_link_of_a_valid_steam_app_id_only() {
    let s = services();
    s.handlers
        .open_web_viewer(SteamLinkKind::Guides, 620)
        .await
        .unwrap();
    assert_eq!(s.web_viewer.of("open"), vec!["open \"guides\" 620"]);
    // PORT-NOTE: a link kind that is no SteamLinkKind ('https://evil.com'), `1.5` and `'620'` as the app id are
    // not values of the typed parameters; the kind is refused where the call is decoded.
    assert!(serde_json::from_str::<SteamLinkKind>("\"https://evil.com\"").is_err());
    assert!(s
        .handlers
        .open_web_viewer(SteamLinkKind::Store, 0)
        .await
        .is_err());
    assert!(s
        .handlers
        .open_web_viewer(SteamLinkKind::Store, 1_i64 << 31)
        .await
        .is_err());
    assert_eq!(s.web_viewer.of("open").len(), 1);
}

#[tokio::test]
async fn validate_actions_scroll_steps_and_bounds() {
    let s = services();
    let handlers = &s.handlers;
    handlers
        .web_viewer_action(WebViewerAction::Reload)
        .await
        .unwrap();
    // PORT-NOTE: 'eval' is no WebViewerAction, `'1;alert(1)'` no number, `'no'` no boolean and a bounds object
    // with an extra key no WebViewerBounds: refused where the call is decoded.
    assert!(serde_json::from_str::<WebViewerAction>("\"eval\"").is_err());
    handlers.scroll_web_viewer(120.0).await.unwrap();
    assert!(handlers.scroll_web_viewer(f64::NAN).await.is_err());
    handlers
        .set_web_viewer_bounds(bounds(1.0, 2.0, 300.0, 200.0))
        .await
        .unwrap();
    assert!(handlers
        .set_web_viewer_bounds(bounds(-1.0, 0.0, 1.0, 1.0))
        .await
        .is_err());
    handlers
        .web_viewer_action(WebViewerAction::OpenLink)
        .await
        .unwrap();
    handlers.set_web_viewer_visible(false).await.unwrap();
    assert_eq!(s.web_viewer.of("setVisible"), vec!["setVisible false"]);
    handlers.close_web_viewer().await.unwrap();
    assert_eq!(
        s.web_viewer.of("action"),
        vec!["action \"reload\"", "action \"open-link\""]
    );
    assert_eq!(s.web_viewer.of("scroll"), vec!["scroll 120"]);
    assert_eq!(s.web_viewer.of("setBounds"), vec!["setBounds 1 2 300 200"]);
    assert_eq!(s.web_viewer.of("close").len(), 1);
}

#[tokio::test]
async fn asks_the_steam_tags_for_refreshed_games_workshop_answer() {
    let s = services();
    s.handlers
        .refresh_metadata(Some(&["g1".to_string(), "g2".to_string()]), None)
        .await
        .unwrap();
    assert!(!s.metadata.is_empty());
    assert_eq!(s.steam_tags.all(), vec!["refreshed [\"g1\", \"g2\"]"]);
}

#[tokio::test]
async fn asks_the_steam_tags_about_a_game_pages_workshop_for_a_valid_game_id_only() {
    let s = services();
    assert_eq!(
        s.handlers.steam_workshop_check("steam:620").await.unwrap(),
        Some(true)
    );
    assert_eq!(s.steam_tags.all(), vec!["checkWorkshop steam:620"]);
    // PORT-NOTE: the original also sent the number `620`: not a `&str`.
    assert!(s.handlers.steam_workshop_check("").await.is_err());
    assert_eq!(s.steam_tags.len(), 1);
    assert_eq!(
        s.handlers.steam_workshop_check("steam:1").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn answers_null_without_the_steam_tags_service() {
    let handlers = create_handlers(unfaked_services());
    assert_eq!(
        handlers.steam_workshop_check("steam:620").await.unwrap(),
        None
    );
}
