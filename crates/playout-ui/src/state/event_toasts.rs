//! The toasts the core's events make in the main window, one formatter per event (playout_shared::parked_notices lists
//! the events). The live listeners (app.rs and the state modules) and the replay of the notices kept while the main
//! window was parked (the core's window park) use the same formatters, so a replayed notice reads exactly like a live
//! one, in the language shown now. A replay shows toasts only: it never touches a store (the page fetched the current
//! state). The port of state/eventToasts.ts.

use playout_shared::parked_notices::{ParkedNotice, PARKED_NOTICE_REPLAY_LIMIT};
use playout_shared::translate_vars;
use playout_shared::types::{
    InstallProgress, InstallState, LaunchErrorPayload, SessionEndedPayload,
};

use super::accounts::import_end_toast;
use super::convert::{trim_skipped_toast, trim_started_toast};
use super::ingame_notice::ingame_notice_toast;
use super::library::LIBRARY_STORE;
use super::metadata_cloud::metadata_cloud_notice_toast;
use super::offline_mode::offline_notice_toast;
use super::ps3_updates::ps3_update_toast;
use super::recomp_image::recomp_held_note_toast;
use super::steam_dlc::steam_dlc_applied_toast;
use super::streaming::{
    streaming_download_toast, streaming_igdb_login_toast, streaming_logins_toast,
    streaming_session_toast, streaming_updates_toast,
};
use super::ui::{show_event_toast_now, EventToast, ToastKind};
use super::upgrades::upgrade_toast;
use crate::i18n::{t, tv};
use crate::lib::format::format_playtime;
use crate::lib::library::display_title;

/// A game's title as the library shows it ("game" while it is not known).
pub fn title_of(game_id: &str) -> String {
    LIBRARY_STORE
        .get_state()
        .by_id
        .get(game_id)
        .map_or_else(|| t("app.unknownGame"), display_title)
}

pub fn session_ended_toast(ended: &SessionEndedPayload) -> EventToast {
    EventToast {
        text: tv(
            "app.sessionEnded",
            translate_vars! {
                "title" => title_of(&ended.game_id),
                "time" => format_playtime(Some(ended.minutes)),
            },
        ),
        kind: None,
        duration_ms: None,
    }
}

/// Background installs (§4.8): the end of a tracked install, good or bad.
pub fn install_end_toast(progress: &InstallProgress) -> Option<EventToast> {
    let title = || translate_vars! { "title" => title_of(&progress.game_id) };
    match progress.state {
        InstallState::Done => Some(EventToast {
            text: tv("app.installDone", title()),
            kind: Some(ToastKind::Success),
            duration_ms: None,
        }),
        InstallState::Failed => Some(EventToast {
            text: progress
                .message
                .clone()
                .unwrap_or_else(|| tv("app.installFailed", title())),
            kind: Some(ToastKind::Error),
            duration_ms: None,
        }),
        _ => None,
    }
}

/// A launch that failed while the page was parked (one from the overlay): a toast, not the dialog. It is old news by
/// the time the user is back, and the overlay already said it.
pub fn launch_failed_toast(failed: &LaunchErrorPayload) -> EventToast {
    EventToast {
        text: tv(
            "app.launchFailed",
            translate_vars! {
                "title" => title_of(&failed.game_id),
                "message" => &failed.error.message,
            },
        ),
        kind: Some(ToastKind::Error),
        duration_ms: Some(8000),
    }
}

/// A notice's toast, by the formatter of its event.
///
/// PORT-NOTE: the record NOTICE_TOASTS. The `match` has to name every channel, as the record's type made a new channel
/// in PARKED_NOTICE_CHANNELS need a formatter.
pub fn notice_toast(notice: &ParkedNotice) -> Option<EventToast> {
    match notice {
        ParkedNotice::SessionEnded(payload) => Some(session_ended_toast(payload)),
        ParkedNotice::InstallProgress(payload) => install_end_toast(payload),
        ParkedNotice::LaunchError(payload) => Some(launch_failed_toast(payload)),
        ParkedNotice::OverlayIngameNotice(payload) => Some(ingame_notice_toast(payload)),
        ParkedNotice::StreamingSession(payload) => streaming_session_toast(payload),
        ParkedNotice::StreamingDownload(payload) => streaming_download_toast(payload),
        ParkedNotice::StreamingUpdates(payload) => Some(streaming_updates_toast(payload)),
        ParkedNotice::StreamingLogins(payload) => Some(streaming_logins_toast(payload)),
        ParkedNotice::StreamingIgdbLogin(payload) => Some(streaming_igdb_login_toast(payload)),
        ParkedNotice::SteamDlcApplied(payload) => Some(steam_dlc_applied_toast(payload)),
        ParkedNotice::MetadataCloudNotice(payload) => Some(metadata_cloud_notice_toast(payload)),
        ParkedNotice::TrimStarted(payload) => Some(trim_started_toast(payload)),
        ParkedNotice::TrimSkipped(payload) => Some(trim_skipped_toast(payload)),
        ParkedNotice::AccountsChanged(account) => import_end_toast(account),
        ParkedNotice::UpgradesProgress(payload) => upgrade_toast(payload),
        ParkedNotice::Ps3UpdateProgress(payload) => ps3_update_toast(payload),
        ParkedNotice::RecompHeldImages(payload) => recomp_held_note_toast(payload.note.as_ref()),
        ParkedNotice::PeerpartyOfflineNotice(payload) => Some(offline_notice_toast(payload)),
    }
}

/// The toasts for notices kept while parked: the newest few, oldest first.
///
/// PORT-NOTE: the original skipped a notice of an unknown channel or with a malformed payload here. A [`ParkedNotice`]
/// is neither: such a notice does not deserialize, so it never gets this far.
pub fn parked_notice_toasts(notices: &[ParkedNotice]) -> Vec<EventToast> {
    let mut toasts: Vec<EventToast> = notices.iter().filter_map(notice_toast).collect();
    toasts.split_off(toasts.len().saturating_sub(PARKED_NOTICE_REPLAY_LIMIT))
}

/// Show the notices kept while the page was parked.
pub fn replay_parked_notices(notices: &[ParkedNotice]) {
    for toast in parked_notice_toasts(notices) {
        show_event_toast_now(Some(toast));
    }
}
