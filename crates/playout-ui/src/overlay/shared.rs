//! Focus keys, tab names and hooks shared by the overlay's components: the port of overlay/shared.ts.

use super::overlay_store::{use_overlay_store, OverlayTab};
use crate::api::client::api;
use crate::i18n::T;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::system::use_system_store;

/// A tab's name in the current language (`t` from use_t(), so the rail and the header follow a language change).
pub fn tab_label(t: &T, tab: OverlayTab) -> String {
    t.t(match tab {
        OverlayTab::Performance => "overlay.tabs.performance",
        OverlayTab::Music => "overlay.tabs.music",
        OverlayTab::Display => "overlay.tabs.display",
        OverlayTab::Downloads => "overlay.tabs.downloads",
        OverlayTab::Friends => "overlay.tabs.friends",
        OverlayTab::Peerparty => "overlay.tabs.peerparty",
        OverlayTab::Settings => "overlay.tabs.settings",
        OverlayTab::Power => "overlay.tabs.power",
    })
}

pub const RAIL_FOCUS_KEY: &str = "overlay:rail";
pub const PANEL_FOCUS_KEY: &str = "overlay:panel";

/// The rail entry of a tab.
pub fn rail_key(tab: OverlayTab) -> String {
    format!("{RAIL_FOCUS_KEY}:{}", tab.as_str())
}

/// The running PlayOut game, as the overlay knows it: the performance status's, the overlay's, or the session's.
pub fn use_running_game_id() -> Option<String> {
    let from_performance =
        use_overlay_store(|s| s.performance.as_ref().and_then(|p| p.game_id.clone()));
    let from_overlay = use_overlay_store(|s| s.game_id.clone());
    let from_session = use_system_store(|s| s.running.as_ref().map(|r| r.game_id.clone()));
    from_performance.or(from_overlay).or(from_session)
}

const LOG: Log = create_log("overlay");

/// Close the overlay; the main process gives the foreground back to the game.
pub fn close_overlay() {
    rt::spawn_detached(async {
        if let Err(err) = api().close_overlay().await {
            LOG.error(format_args!("closeOverlay failed: {err}"));
        }
    });
}
