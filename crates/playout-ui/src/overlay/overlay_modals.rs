//! The overlay's dialogs: the port of overlay/OverlayModals.tsx.

use dioxus::prelude::*;

use crate::components::confirm_dialog::ConfirmDialog;
use crate::state::ui::{use_ui_store, Modal, UI_STORE};

/// The overlay's modal host: only confirmations open here (Quit game, the power menu). App's ModalHost is not used:
/// it brings every screen of the main window with it.
#[component]
pub fn OverlayModals() -> Element {
    let modals = use_ui_store(|s| s.modals.clone());
    let confirm = modals.last().and_then(|top| match &top.modal {
        Modal::Confirm {
            title,
            message,
            confirm_label,
            danger,
            on_confirm,
            ..
        } => Some((
            top.id,
            title.clone(),
            message.clone(),
            confirm_label.clone(),
            danger.unwrap_or(false),
            on_confirm.clone(),
        )),
        _ => None,
    });
    rsx! {
        // Keyed by the dialog: another one opening in its place is a new one.
        for (id, title, message, confirm_label, danger, on_confirm) in confirm {
            ConfirmDialog {
                key: "{id}",
                title,
                message,
                confirm_label,
                danger,
                on_confirm: move |checked: bool| on_confirm(checked),
                on_close: move |_: ()| UI_STORE.close_modal(Some(id)),
            }
        }
    }
}
