//! The yes/no dialog: the port of ConfirmDialog.tsx.

use dioxus::prelude::*;

use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::toggle::Toggle;
use crate::i18n::use_t;
/// The switch under the message; the same type the ui store's `Modal::Confirm` carries.
pub use crate::state::ui::ConfirmOption;

#[derive(Props, Clone, PartialEq)]
pub struct ConfirmDialogProps {
    #[props(into)]
    pub title: String,
    #[props(into)]
    pub message: String,
    #[props(default, into)]
    pub confirm_label: Option<String>,
    #[props(default, into)]
    pub cancel_label: Option<String>,
    /// Red confirm button and Cancel focused first.
    #[props(default)]
    pub danger: bool,
    /// A switch under the message (e.g. "Also delete its updates and DLC"); its state is passed to `on_confirm`.
    #[props(default)]
    pub option: Option<ConfirmOption>,
    /// Called with whether the option is checked.
    pub on_confirm: EventHandler<bool>,
    /// Cancel / B / Escape, and after confirming.
    pub on_close: EventHandler<()>,
}

/// Narrow yes/no dialog. Focus starts on Confirm, or on Cancel for dangerous actions.
#[component]
pub fn ConfirmDialog(props: ConfirmDialogProps) -> Element {
    let ConfirmDialogProps {
        title,
        message,
        confirm_label,
        cancel_label,
        danger,
        option,
        on_confirm,
        on_close,
    } = props;
    let t = use_t();
    let initially_checked = option.as_ref().is_some_and(|option| option.checked);
    let mut checked = use_signal(|| initially_checked);
    let confirm = move |_: ()| {
        on_confirm.call(checked());
        on_close.call(());
    };
    let cancel_text = cancel_label.unwrap_or_else(|| t.t("components.confirmDialog.cancel"));
    let confirm_text = confirm_label.unwrap_or_else(|| t.t("components.confirmDialog.confirm"));
    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            class: "confirm-dialog",
            focus_key: "confirm",
            preferred_child_focus_key: if danger { "confirm:cancel" } else { "confirm:ok" },
            title,
            on_close,
            footer: rsx! {
                Button { focus_key: "confirm:cancel", on_press: on_close, "{cancel_text}" }
                Button {
                    focus_key: "confirm:ok",
                    variant: if danger { ButtonVariant::Danger } else { ButtonVariant::Primary },
                    on_press: confirm,
                    "{confirm_text}"
                }
            },
            p { class: "dialog__message", "{message}" }
            if let Some(option) = option {
                Toggle {
                    focus_key: "confirm:option",
                    label: option.label,
                    description: option.description,
                    checked: checked(),
                    on_change: move |on: bool| checked.set(on),
                }
            }
        }
    }
}
