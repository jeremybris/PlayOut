//! The metadata cloud in the UI: its status, the owner's open suggestions, and the toasts of its notices. The port of
//! state/metadataCloud.ts.
//!
//! Importing the module subscribed to 'metadata-cloud:status' and 'metadata-cloud:notice': [`init`].

use std::cell::Cell;

use playout_shared::metadata_cloud::{
    MetadataCloudNotice, MetadataCloudNoticeKind, MetadataCloudStatus, MetadataSuggestion,
};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};

use super::ui::{show_event_toast, EventToast, ToastKind};
use crate::api::client::api;
use crate::api_ctx;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("metadata-cloud");

/// The metadata cloud in the UI (Settings › Metadata › Cloud metadata): its status, and for the owner the open
/// suggestions. Kept current by 'metadata-cloud:status'; 'metadata-cloud:notice' (an edit published, suggested,
/// queued or refused) becomes a toast wherever the user is. Subscribed once in [`init`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetadataCloudState {
    pub status: Option<MetadataCloudStatus>,
    pub suggestions: Option<Shared<Vec<MetadataSuggestion>>>,
    pub suggestions_error: Option<String>,
    pub loading_suggestions: bool,
}

pub static METADATA_CLOUD_STORE: StoreApi<MetadataCloudState> = create(MetadataCloudState::default);

/// `useMetadataCloudStore(selector)`.
pub fn use_metadata_cloud_store<S: PartialEq + 'static>(
    selector: impl Fn(&MetadataCloudState) -> S + 'static,
) -> S {
    METADATA_CLOUD_STORE.use_select(selector)
}

impl StoreApi<MetadataCloudState> {
    pub async fn load(&'static self) {
        match api().get_metadata_cloud_status().await {
            Ok(status) => self.set_state(|s| s.status = Some(status)),
            Err(err) => LOG.error(format_args!("getMetadataCloudStatus failed: {err}")),
        }
    }

    pub async fn load_suggestions(&'static self) {
        self.set_state(|s| {
            s.loading_suggestions = true;
            s.suggestions_error = None;
        });
        match api().list_metadata_suggestions().await {
            Ok(suggestions) => self.set_state(|s| s.suggestions = Some(Shared::new(suggestions))),
            Err(err) => {
                LOG.error(format_args!("listMetadataSuggestions failed: {err}"));
                self.set_state(|s| s.suggestions_error = Some(ipc_error_message(&err)));
            }
        }
        self.set_state(|s| s.loading_suggestions = false);
    }

    /// Drop one suggestion from the list after it was approved or rejected.
    pub fn remove_suggestion(&'static self, number: i64) {
        self.set_state(|s| {
            s.suggestions = s
                .suggestions
                .as_ref()
                .map(|list| list.updated(|list| list.retain(|x| x.number != number)));
        });
    }
}

pub fn metadata_cloud_notice_toast(notice: &MetadataCloudNotice) -> EventToast {
    let (kind, duration_ms) = match notice.kind {
        MetadataCloudNoticeKind::Error => (ToastKind::Error, Some(8000)),
        MetadataCloudNoticeKind::Published | MetadataCloudNoticeKind::Suggested => {
            (ToastKind::Success, None)
        }
        MetadataCloudNoticeKind::Queued => (ToastKind::Info, Some(6000)),
        MetadataCloudNoticeKind::Unchanged => (ToastKind::Info, None),
    };
    EventToast {
        text: notice.message.clone(),
        kind: Some(kind),
        duration_ms,
    }
}

/// What importing the module did: follow the cloud's status and show its notices. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::MetadataCloudStatus, |event| {
        let PlayOutEvent::MetadataCloudStatus(status) = event else {
            return;
        };
        let was_owner =
            METADATA_CLOUD_STORE.with(|s| s.status.as_ref().is_some_and(|before| before.owner));
        METADATA_CLOUD_STORE.set_state(|s| s.status = Some(status.clone()));
        // A token that stopped working hides the list it fed.
        if was_owner && !status.owner {
            METADATA_CLOUD_STORE.set_state(|s| {
                s.suggestions = None;
                s.suggestions_error = None;
            });
        }
    });
    let _ = api_ctx::on(PlayOutEventName::MetadataCloudNotice, |event| {
        let PlayOutEvent::MetadataCloudNotice(notice) = event else {
            return;
        };
        show_event_toast(Some(metadata_cloud_notice_toast(notice)));
    });
}
