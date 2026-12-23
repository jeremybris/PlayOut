//! Port of webViewer.test.ts.

use std::sync::Arc;

use parking_lot::Mutex;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerState};

use super::emitter::create_emitter;
use super::web_viewer::create_web_viewer_mock;

#[tokio::test]
async fn reports_the_address_it_would_show_a_history_to_try_and_closing() {
    let emitter = create_emitter();
    let seen: Arc<Mutex<Vec<WebViewerState>>> = Arc::default();
    let _off = emitter.on(PlayOutEventName::WebViewerState, {
        let seen = Arc::clone(&seen);
        move |event| {
            if let PlayOutEvent::WebViewerState(state) = event {
                seen.lock().push(state.clone());
            }
        }
    });
    let mock = create_web_viewer_mock(emitter, None);
    let opened = mock
        .api
        .open_web_viewer(SteamLinkKind::Pcgamingwiki, 620)
        .await
        .unwrap();
    assert!(opened.open);
    assert_eq!(opened.kind, Some(SteamLinkKind::Pcgamingwiki));
    assert_eq!(
        opened.url.as_deref(),
        Some("https://www.pcgamingwiki.com/api/appid.php?appid=620")
    );
    assert_eq!(opened.host.as_deref(), Some("www.pcgamingwiki.com"));
    assert!(!opened.can_go_back);
    assert!(opened.can_go_forward);

    mock.api
        .web_viewer_action(WebViewerAction::Forward)
        .await
        .unwrap();
    assert!(mock.state().can_go_back);
    assert!(!mock.state().can_go_forward);

    mock.api.close_web_viewer().await.unwrap();
    assert!(!mock.state().open);
    let opens: Vec<bool> = seen.lock().iter().map(|s| s.open).collect();
    assert_eq!(opens, [true, true, false]);
}
