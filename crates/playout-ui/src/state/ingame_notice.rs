//! The in-game overlay was turned off for a game after a crash or a fault (the core's in-game overlay session): the
//! main window says so once, with the Borderless tip. The overlay pages (window and in-game) load the same bundle and
//! ignore it. The port of state/ingameNotice.ts.

use std::cell::Cell;

use playout_shared::types::{OverlayIngameNoticePayload, PlayOutEvent, PlayOutEventName};

use super::ui::{show_event_toast, EventToast, ToastKind};
use crate::api_ctx;
use crate::lib::overlay_page::is_overlay_page;
use crate::window_local::WindowLocal;

pub fn ingame_notice_toast(notice: &OverlayIngameNoticePayload) -> EventToast {
    EventToast {
        text: notice.message.clone(),
        kind: Some(ToastKind::Error),
        duration_ms: Some(10_000),
    }
}

/// What importing the module did: the main window shows the notice. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) || is_overlay_page() {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::OverlayIngameNotice, |event| {
        let PlayOutEvent::OverlayIngameNotice(notice) = event else {
            return;
        };
        show_event_toast(Some(ingame_notice_toast(notice)));
    });
}
