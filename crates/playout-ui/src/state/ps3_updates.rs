//! PS3 game updates as the core reports them, and the toasts of the automatic pass. The port of state/ps3Updates.ts.
//!
//! Importing the module subscribed to 'ps3-update:progress': [`init`].

use std::cell::Cell;

use playout_shared::translate_vars;
use playout_shared::types::{
    PlayOutEvent, PlayOutEventName, Ps3UpdateProgress, Ps3UpdateProgressPhase,
};

use super::ui::{show_event_toast, EventToast, ToastKind};
use crate::api_ctx;
use crate::i18n::tv;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

/// PS3 game updates as the core reports them ('ps3-update:progress', the core's PS3 update service): the one being
/// checked, downloaded or installed shows as a bottom bar; the automatic pass's finished install or failure shows as a
/// toast (one started from the game menu toasts its result there).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ps3UpdateState {
    pub current: Option<Ps3UpdateProgress>,
}

pub static PS3_UPDATE_STORE: StoreApi<Ps3UpdateState> = create(Ps3UpdateState::default);

/// `usePs3UpdateStore(selector)`.
pub fn use_ps3_update_store<S: PartialEq + 'static>(
    selector: impl Fn(&Ps3UpdateState) -> S + 'static,
) -> S {
    PS3_UPDATE_STORE.use_select(selector)
}

/// The automatic pass's finished install or failure (one started from the game menu toasts its result there).
pub fn ps3_update_toast(p: &Ps3UpdateProgress) -> Option<EventToast> {
    if p.manual {
        return None;
    }
    if p.phase == Ps3UpdateProgressPhase::Done {
        if let Some(version) = p.version.as_deref().filter(|version| !version.is_empty()) {
            return Some(EventToast {
                text: tv(
                    "state.ps3Updates.updated",
                    translate_vars! { "title" => &p.title, "version" => version },
                ),
                kind: Some(ToastKind::Success),
                duration_ms: None,
            });
        }
    }
    if p.phase == Ps3UpdateProgressPhase::Failed {
        if let Some(message) = p.message.as_ref().filter(|message| !message.is_empty()) {
            return Some(EventToast {
                text: message.clone(),
                kind: Some(ToastKind::Error),
                duration_ms: None,
            });
        }
    }
    None
}

/// What importing the module did: follow 'ps3-update:progress'. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::Ps3UpdateProgress, |event| {
        let PlayOutEvent::Ps3UpdateProgress(p) = event else {
            return;
        };
        let active = matches!(
            p.phase,
            Ps3UpdateProgressPhase::Checking
                | Ps3UpdateProgressPhase::Downloading
                | Ps3UpdateProgressPhase::Installing
        );
        PS3_UPDATE_STORE.set_state(|s| s.current = active.then(|| p.clone()));
        show_event_toast(ps3_update_toast(p));
    });
}
