//! The RetroAchievements account of Settings › Emulators as the core last reported it, and the notification that answers
//! an edit of it. The port of state/retroachievements.ts.

use std::cell::Cell;

use playout_shared::translate_vars;
use playout_shared::types::{
    PlayOutEvent, PlayOutEventName, RetroAchievementsStatus, RetroAchievementsStatusState,
};

use super::ui::{ToastKind, UI_STORE};
use crate::api::client::api;
use crate::api_ctx;
use crate::i18n::{t, tv};
use crate::lib::log::{create_log, Log};
use crate::react::use_mount;
use crate::rt;
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("retroachievements");

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RetroAchievementsState {
    /// The account as the core last reported it; `None` until the first answer.
    pub status: Option<RetroAchievementsStatus>,
}

pub static RETRO_ACHIEVEMENTS_STORE: StoreApi<RetroAchievementsState> =
    create(RetroAchievementsState::default);

/// `useRetroAchievementsStore(selector)`.
pub fn use_retro_achievements_store<S: PartialEq + 'static>(
    selector: impl Fn(&RetroAchievementsState) -> S + 'static,
) -> S {
    RETRO_ACHIEVEMENTS_STORE.use_select(selector)
}

static STARTED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
/// Set by an edit of the username or key: the first definite answer with a higher revision is shown as a notification.
/// Kept here, not in the Settings section, so the answer still shows after the section closes.
static ANNOUNCE_AFTER: WindowLocal<Cell<Option<i64>>> = WindowLocal::new(|| Cell::new(None));

fn receive(status: &RetroAchievementsStatus) {
    // get_retro_achievements_status may answer after a newer event.
    if RETRO_ACHIEVEMENTS_STORE.with(|s| {
        s.status
            .as_ref()
            .is_some_and(|current| current.revision > status.revision)
    }) {
        return;
    }
    RETRO_ACHIEVEMENTS_STORE.set_state(|s| s.status = Some(status.clone()));
    let Some(after) = ANNOUNCE_AFTER.get() else {
        return;
    };
    if status.revision <= after || status.state == RetroAchievementsStatusState::Checking {
        return;
    }
    ANNOUNCE_AFTER.set(None);
    announce(status);
}

/// One notification for an answer: signed in, rejected, unreachable or a failed sync.
pub fn announce(status: &RetroAchievementsStatus) {
    let toast = |text: String, kind: ToastKind| {
        UI_STORE.toast(&text, Some(kind), None);
    };
    match status.state {
        RetroAchievementsStatusState::SignedIn => {
            match status.message.as_deref().filter(|m| !m.is_empty()) {
                Some(message) => toast(
                    tv("state.ra.note", translate_vars! { "message" => message }),
                    ToastKind::Info,
                ),
                None => toast(
                    tv(
                        "state.ra.signedIn",
                        translate_vars! { "user" => status.user.as_deref().unwrap_or("") },
                    ),
                    ToastKind::Success,
                ),
            }
        }
        RetroAchievementsStatusState::Invalid => toast(
            status
                .message
                .clone()
                .unwrap_or_else(|| t("state.ra.notSignedIn")),
            ToastKind::Error,
        ),
        RetroAchievementsStatusState::Error => toast(
            status
                .message
                .clone()
                .unwrap_or_else(|| t("state.ra.unreachable")),
            ToastKind::Info,
        ),
        RetroAchievementsStatusState::SignedOut | RetroAchievementsStatusState::Checking => {}
    }
}

/// Subscribe once for the app's lifetime; later calls do nothing.
pub fn start_retro_achievements_status() {
    if STARTED.replace(true) {
        return;
    }
    // Never stopped: it lives as long as the window.
    let _ = api_ctx::on(PlayOutEventName::RetroachievementsStatus, |event| {
        let PlayOutEvent::RetroachievementsStatus(status) = event else {
            return;
        };
        receive(status);
    });
    rt::spawn_detached(async move {
        match api().get_retro_achievements_status().await {
            Ok(status) => receive(&status),
            Err(err) => LOG.error(format_args!("getRetroAchievementsStatus failed: {err}")),
        }
    });
}

/// The username or key was just edited: announce the answer to it, whenever it comes.
pub fn announce_next_retro_answer() {
    let revision =
        RETRO_ACHIEVEMENTS_STORE.with(|s| s.status.as_ref().map_or(-1, |status| status.revision));
    ANNOUNCE_AFTER.set(Some(revision));
}

/// Sync now answers for itself: no notification for the same answer from the edit path.
pub fn claim_retro_answer() {
    ANNOUNCE_AFTER.set(None);
}

/// The account's current status, kept live by 'retroachievements:status'.
pub fn use_retro_achievements_status() -> Option<RetroAchievementsStatus> {
    use_mount(start_retro_achievements_status);
    use_retro_achievements_store(|s| s.status.clone())
}

/// True while the account is usable: signed in, or syncing as a known user.
pub fn retro_signed_in(status: Option<&RetroAchievementsStatus>) -> bool {
    status.is_some_and(|status| match status.state {
        RetroAchievementsStatusState::SignedIn => true,
        RetroAchievementsStatusState::Checking => {
            status.user.as_deref().is_some_and(|user| !user.is_empty())
        }
        _ => false,
    })
}
