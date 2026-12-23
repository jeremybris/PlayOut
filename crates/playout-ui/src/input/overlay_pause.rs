//! PlayOut's main window: no gamepad actions while the overlay is open.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use playout_shared::api::{ApiResult, PlayOutApi};
use playout_shared::overlay::OverlayState;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use super::gamepad::{set_gamepad_paused, EventSource};
use crate::react::Unsubscribe;
use crate::rt;

/// `Pick<PlayOutApi, 'on' | 'getOverlayState'>`: what [`pause_gamepad_while_overlay_open`] needs of the API.
pub trait OverlayStateSource: EventSource {
    fn overlay_state(&self) -> LocalBoxFuture<'static, ApiResult<OverlayState>>;
}

impl OverlayStateSource for Arc<dyn PlayOutApi> {
    fn overlay_state(&self) -> LocalBoxFuture<'static, ApiResult<OverlayState>> {
        let api = self.clone();
        Box::pin(async move { api.get_overlay_state().await })
    }
}

/// PlayOut's main window: no gamepad actions while the overlay is open. The overlay window takes focus over PlayOut,
/// but Chromium still hands the pads to the visible main window under it, so A / B / the d-pad would act in both.
/// Follows 'overlay:state' and starts from `get_overlay_state()`; returns the function that stops following (and
/// resumes the pad).
pub fn pause_gamepad_while_overlay_open(source: impl OverlayStateSource) -> Unsubscribe {
    let heard = Rc::new(Cell::new(false));
    let off = source.on_event(PlayOutEventName::OverlayState, {
        let heard = heard.clone();
        Rc::new(move |event: &PlayOutEvent| {
            let PlayOutEvent::OverlayState(state) = event else {
                return;
            };
            heard.set(true);
            set_gamepad_paused(state.open);
        })
    });
    let answer = source.overlay_state();
    rt::spawn_detached(async move {
        match answer.await {
            Ok(state) => {
                // An event that arrived meanwhile is newer than this answer.
                if !heard.get() {
                    set_gamepad_paused(state.open);
                }
            }
            Err(err) => tracing::warn!("[playout:gamepad] getOverlayState failed: {err}"),
        }
    });
    Box::new(move || {
        off();
        set_gamepad_paused(false);
    })
}
