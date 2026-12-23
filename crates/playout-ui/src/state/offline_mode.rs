//! Offline Mode (Settings › Library, the core's PeerParty offline release): the state of its own PeerParty (downloaded,
//! downloading, failed) for the Settings status line, from `peer_party_offline_status` and 'peerparty:offline', and the
//! toast the core sends when Offline Mode is on but a game started normally ('peerparty:offline-notice': anti-cheat, no
//! program ...). The overlay pages load the same bundle and ignore the notice (the main window shows it). The port of
//! state/offlineMode.ts.
//!
//! Importing the module subscribed to 'peerparty:offline-notice': [`init`].

use std::cell::Cell;

use crate::rt::spawn;
use playout_shared::peerparty::OfflineModeStatus;
use playout_shared::types::{PeerpartyOfflineNoticePayload, PlayOutEvent, PlayOutEventName};

use super::ui::{show_event_toast, EventToast, ToastKind};
use crate::api::client::api;
use crate::api_ctx;
use crate::lib::log::{create_log, Log};
use crate::lib::overlay_page::is_overlay_page;
use crate::react::{cleanup, no_cleanup, use_effect_with};
use crate::rt;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("offline-mode");

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OfflineModeState {
    /// The latest status, `None` until first asked.
    pub status: Option<OfflineModeStatus>,
    /// Try again was pressed and has not answered yet.
    pub retrying: bool,
}

pub static OFFLINE_MODE_STORE: StoreApi<OfflineModeState> = create(OfflineModeState::default);

/// `useOfflineModeStore(selector)`.
pub fn use_offline_mode_store<S: PartialEq + 'static>(
    selector: impl Fn(&OfflineModeState) -> S + 'static,
) -> S {
    OFFLINE_MODE_STORE.use_select(selector)
}

pub fn offline_notice_toast(notice: &PeerpartyOfflineNoticePayload) -> EventToast {
    EventToast {
        text: notice.message.clone(),
        kind: Some(ToastKind::Info),
        duration_ms: Some(8000),
    }
}

static LISTENING: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

fn listen() {
    if LISTENING.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::PeerpartyOffline, |event| {
        let PlayOutEvent::PeerpartyOffline(status) = event else {
            return;
        };
        OFFLINE_MODE_STORE.set_state(|s| s.status = Some(status.clone()));
    });
}

/// Offline Mode's PeerParty while `active` (the toggle is on): asked of the core, then kept current by its events.
pub fn use_offline_mode_status(active: bool) -> Option<OfflineModeStatus> {
    use_effect_with(active, |&active| {
        listen();
        if !active {
            return no_cleanup();
        }
        let task = spawn(async move {
            match api().peer_party_offline_status().await {
                Ok(status) => OFFLINE_MODE_STORE.set_state(|s| s.status = Some(status)),
                Err(err) => LOG.warn(format_args!("peerPartyOfflineStatus failed: {err}")),
            }
        });
        cleanup(move || task.cancel())
    });
    use_offline_mode_store(|s| s.status.clone())
}

/// Settings › Library's Try again: download Offline Mode's PeerParty now.
pub fn retry_offline_download() {
    listen();
    if OFFLINE_MODE_STORE.with(|s| s.retrying) {
        return;
    }
    OFFLINE_MODE_STORE.set_state(|s| s.retrying = true);
    rt::spawn_detached(async move {
        match api().peer_party_offline_refresh().await {
            Ok(status) => OFFLINE_MODE_STORE.set_state(|s| s.status = Some(status)),
            Err(err) => LOG.warn(format_args!("peerPartyOfflineRefresh failed: {err}")),
        }
        OFFLINE_MODE_STORE.set_state(|s| s.retrying = false);
    });
}

/// What importing the module did: the main window shows the notices. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) || is_overlay_page() {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::PeerpartyOfflineNotice, |event| {
        let PlayOutEvent::PeerpartyOfflineNotice(notice) = event else {
            return;
        };
        show_event_toast(Some(offline_notice_toast(notice)));
    });
}
