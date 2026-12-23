//! The toasts: the port of Toast.tsx.

use dioxus::prelude::*;

use crate::cx;
use crate::icons::{CircleAlert, CircleCheck, Info, LucideIcon, TriangleAlert};
use crate::react::*;
use crate::rt;
use crate::state::ui::{use_ui_store, Toast as ToastData, ToastKind, UI_STORE};

#[derive(Props, Clone, PartialEq)]
pub struct ToastProps {
    pub toast: ToastData,
    /// Remove the toast with the given id (ToastHost passes the store action).
    pub on_dismiss: EventHandler<i64>,
}

/// One toast pill; dismisses itself at toast.created_at + toast.duration_ms or on click. The deadline is
/// computed from the toast's own timestamp, so a re-run of the effect (another toast arriving or leaving)
/// never extends its time on screen.
#[component]
pub fn Toast(props: ToastProps) -> Element {
    let ToastProps { toast, on_dismiss } = props;
    let id = toast.id;
    use_effect_with(
        (id, toast.created_at, toast.duration_ms),
        move |&(id, created_at, duration_ms)| {
            let remaining = (created_at + duration_ms - rt::date_now()).max(0);
            let timer = rt::set_timeout(remaining as u64, move || on_dismiss.call(id));
            move || rt::clear_timeout(timer)
        },
    );
    let Icon: LucideIcon = match toast.kind {
        ToastKind::Success => CircleCheck,
        ToastKind::Error => CircleAlert,
        ToastKind::Warning => TriangleAlert,
        ToastKind::Info => Info,
    };
    rsx! {
        div {
            class: cx!("toast", format!("toast--{}", toast.kind.as_str())),
            role: "status",
            onclick: move |_| on_dismiss.call(id),
            span { class: "toast__icon", Icon {} }
            span { "{toast.text}" }
        }
    }
}

/// Renders the ui store's toasts bottom-centre. Mount once in App.
#[component]
pub fn ToastHost() -> Element {
    let toasts = use_ui_store(|s| s.toasts.clone());
    if toasts.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "toast-host", aria_live: "polite",
            for toast in toasts.iter() {
                Toast {
                    key: "{toast.id}",
                    toast: toast.clone(),
                    on_dismiss: move |id| UI_STORE.dismiss_toast(id),
                }
            }
        }
    }
}
