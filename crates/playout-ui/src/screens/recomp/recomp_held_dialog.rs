//! What to do with a disc image that was moved aside for a recompilation's test run: the port of RecompHeldDialog.tsx.

use dioxus::prelude::*;
use playout_shared::recomp::{RecompHeldAnswer, RecompHeldImage, RecompHeldState};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::i18n::use_t;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::use_latest;
use crate::rt;
use crate::state::recomp_image::{dismiss_recomp_held, held_what, recomp_held_message};
use crate::state::ui::{ToastKind, UI_STORE};

use super::recomp_versions::use_alive;

const LOG: Log = create_log("recomp-held-dialog");
const KEY: &str = "recompheld";

#[derive(Props, Clone, PartialEq)]
pub struct RecompHeldDialogProps {
    pub item: RecompHeldImage,
    pub on_close: EventHandler<()>,
}

/// After "Delete the original disc image?" PlayOut moved the image aside and started the recompilation to check it
/// runs without it (the core's recomp service). Asked by App, one at a time, when that check has a verdict:
/// - it did not start or closed right after it started ('crashed'): Restore (focused first) puts the files back where
///   they were and the card is an ordinary game again; Delete anyway moves them to the Recycle Bin;
/// - it was not started for another reason, or the check did not finish: Restore, Test again or Delete anyway;
/// - it ran but the Recycle Bin refused the files: Restore or Delete anyway (tries again).
///
/// B / Escape is "Not now": the files stay aside and the question comes back at PlayOut's next start.
#[component]
pub fn RecompHeldDialog(props: RecompHeldDialogProps) -> Element {
    let RecompHeldDialogProps { item, on_close } = props;
    let t = use_t();
    let mut busy = use_signal(|| false);
    let alive = use_alive();
    let latest_close = use_latest(on_close);
    let text = recomp_held_message(&item);
    let can_retry = matches!(
        item.state,
        RecompHeldState::NotTested | RecompHeldState::Interrupted
    );

    let answer = use_callback({
        let item = item.clone();
        let t = t.clone();
        move |picked: RecompHeldAnswer| {
            if busy() {
                return;
            }
            busy.set(true);
            dismiss_recomp_held(&item);
            let item = item.clone();
            let t = t.clone();
            let alive = alive.clone();
            rt::spawn_detached(async move {
                match api().answer_recomp_held_image(&item.hold_id, picked).await {
                    Ok(result) => {
                        let kind = if result.ok {
                            ToastKind::Success
                        } else {
                            ToastKind::Error
                        };
                        UI_STORE.toast(&result.message, Some(kind), None);
                    }
                    Err(err) => {
                        LOG.error(format_args!("answerRecompHeldImage failed: {err}"));
                        let mut message = ipc_error_message(&err);
                        if message.is_empty() {
                            message = t.tv(
                                "recomp.held.answerFailed",
                                translate_vars! { "what" => held_what(&item) },
                            );
                        }
                        UI_STORE.toast(&message, Some(ToastKind::Error), None);
                    }
                }
                if alive.get() {
                    let on_close = latest_close.cloned();
                    on_close.call(());
                }
            });
        }
    });
    let later = use_callback({
        let item = item.clone();
        move |_: ()| {
            dismiss_recomp_held(&item);
            on_close.call(());
        }
    });

    // The title without its question mark, which goes after the game's name.
    let mut question = text.title.chars();
    question.next_back();
    let aria_label = format!("{} ({})?", question.as_str(), item.game_title);
    let files = item.files.join(", ");

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            class: "confirm-dialog",
            focus_key: KEY,
            preferred_child_focus_key: "{KEY}:restore",
            title: text.title.clone(),
            on_close: later,
            aria_label,
            footer: rsx! {
                Button {
                    focus_key: "{KEY}:delete",
                    variant: ButtonVariant::Danger,
                    on_press: move |_: ()| answer.call(RecompHeldAnswer::Delete),
                    {t.t("recomp.held.deleteAnyway")}
                }
                if can_retry {
                    Button {
                        focus_key: "{KEY}:retry",
                        on_press: move |_: ()| answer.call(RecompHeldAnswer::Retry),
                        {t.t("recomp.held.testAgain")}
                    }
                }
                Button {
                    focus_key: "{KEY}:restore",
                    variant: ButtonVariant::Primary,
                    on_press: move |_: ()| answer.call(RecompHeldAnswer::Restore),
                    {t.t("recomp.held.restore")}
                }
            },
            p { class: "dialog__message", "{text.message}" }
            if item.files.len() > 1 {
                p { class: "dialog__message", "{files}" }
            }
        }
    }
}
