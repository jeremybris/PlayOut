//! "Delete the original disc image?": the port of RecompImageDialog.tsx.

use dioxus::prelude::*;
use playout_shared::api::RecompImageOfferAnswer;
use playout_shared::recomp::{RecompDeleteChoice, RecompImageOffer};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::components::modal::{Modal, ModalSize};
use crate::components::select_field::{SelectField, SelectFieldVariant, SelectOption};
use crate::i18n::use_t;
use crate::lib::format::format_bytes;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::react::{set_if_changed, use_effect_with, use_latest};
use crate::rt;
use crate::state::recomp_image::{
    delete_to_send, dismiss_recomp_image_offer, initial_delete_choice, recomp_delete_options,
    recomp_image_message, use_recomp_image_store, wanted_delete_choice,
};
use crate::state::ui::{ToastKind, UI_STORE};

use super::recomp_versions::use_alive;

const LOG: Log = create_log("recomp-image-dialog");
const KEY: &str = "recompimage";

#[derive(Props, Clone, PartialEq)]
pub struct RecompImageDialogProps {
    pub offer: RecompImageOffer,
    pub on_close: EventHandler<()>,
}

/// "Delete the original disc image?" (the core's recomp image_offer), asked by App one question at a time: Delete
/// moves what the Delete dropdown picks to the Recycle Bin: the image (its whole file set; the card stays and starts
/// the recompilation), the game folder PlayOut unpacked for the setup program, or both. The dropdown shows only when
/// the question offers more than one of them (it opens a list: A / click picks, B closes it). Keep it is remembered by
/// the core for everything asked about. B / Escape is "Not now": asked again at PlayOut's next start. Keep it is
/// focused first.
#[component]
pub fn RecompImageDialog(props: RecompImageDialogProps) -> Element {
    let RecompImageDialogProps { offer, on_close } = props;
    let t = use_t();
    let wanted = use_recomp_image_store({
        let offer = offer.clone();
        move |s| wanted_delete_choice(s, &offer)
    });
    let mut busy = use_signal(|| false);
    let alive = use_alive();
    let latest_close = use_latest(on_close);
    let options = recomp_delete_options(offer.file_name.as_deref(), offer.folder.as_ref());
    let mut choice = use_signal(|| initial_delete_choice(&options, wanted));
    // The Recompilation page's choice arriving after the question opened is taken over.
    // PORT-NOTE: the original compared it with the last one seen while rendering; writing a signal in a render is not
    // allowed here, so an effect does it (its first run finds the choice the question opened with).
    use_effect_with(wanted, {
        let options = options.clone();
        move |wanted| {
            if let Some(wanted) = *wanted {
                if options.iter().any(|o| o.value == wanted) {
                    set_if_changed(&mut choice, wanted);
                }
            }
        }
    });
    let size = offer.total_bytes.map(|bytes| format_bytes(bytes as i64));
    let folder_size = offer
        .folder
        .as_ref()
        .and_then(|folder| folder.total_bytes)
        .map(|bytes| format_bytes(bytes as i64));
    // An empty name counts as none, as the original's truthiness test had it.
    let file_name = offer.file_name.clone().filter(|name| !name.is_empty());

    let answer = use_callback({
        let key = offer.key.clone();
        let file_name = file_name.clone();
        let t = t.clone();
        move |picked: RecompImageOfferAnswer| {
            if busy() {
                return;
            }
            busy.set(true);
            dismiss_recomp_image_offer(&key);
            let key = key.clone();
            let file_name = file_name.clone();
            let t = t.clone();
            let alive = alive.clone();
            rt::spawn_detached(async move {
                match api().answer_recomp_image_offer(&key, picked).await {
                    Ok(result) => {
                        if !result.ok {
                            UI_STORE.toast(&result.message, Some(ToastKind::Error), None);
                        } else if picked != RecompImageOfferAnswer::Keep {
                            UI_STORE.toast(&result.message, Some(ToastKind::Success), None);
                        }
                    }
                    Err(err) => {
                        LOG.error(format_args!("answerRecompImageOffer failed: {err}"));
                        let mut message = ipc_error_message(&err);
                        if message.is_empty() {
                            message = match &file_name {
                                Some(file) => t.tv(
                                    "recomp.image.deleteFailed",
                                    translate_vars! { "what" => file },
                                ),
                                None => t.t("recomp.image.deleteFolderFailed"),
                            };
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
        let key = offer.key.clone();
        move |_: ()| {
            dismiss_recomp_image_offer(&key);
            on_close.call(());
        }
    });
    let delete = use_callback({
        let options = options.clone();
        let t = t.clone();
        move |_: ()| {
            // What the question offers changed while it was open: never send something else than was picked.
            let picked: RecompDeleteChoice = choice();
            if let Some(send) = delete_to_send(&options, picked) {
                answer.call(send.into());
            } else {
                choice.set(initial_delete_choice(&options, None));
                UI_STORE.toast(&t.t("recomp.image.changed"), Some(ToastKind::Info), None);
            }
        }
    });

    let game = translate_vars! { "game" => &offer.game_title };
    let (title, aria_label) = if file_name.is_some() {
        (
            t.t("recomp.image.titleImage"),
            t.tv("recomp.image.ariaImage", game),
        )
    } else {
        (
            t.t("recomp.image.titleFolder"),
            t.tv("recomp.image.ariaFolder", game),
        )
    };
    let message = recomp_image_message(&offer, size.as_deref(), folder_size.as_deref());
    let files = offer.files.join(", ");
    let select_options: Vec<SelectOption<RecompDeleteChoice>> = options
        .iter()
        .map(|o| SelectOption::new(o.value, o.label.clone()))
        .collect();

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            class: "confirm-dialog",
            focus_key: KEY,
            preferred_child_focus_key: "{KEY}:keep",
            title,
            on_close: later,
            aria_label,
            footer: rsx! {
                Button {
                    focus_key: "{KEY}:keep",
                    on_press: move |_: ()| answer.call(RecompImageOfferAnswer::Keep),
                    {t.t("recomp.image.keep")}
                }
                if select_options.len() > 1 {
                    SelectField {
                        variant: SelectFieldVariant::Pill,
                        label: t.t("recomp.image.whatToDelete"),
                        focus_key: "{KEY}:what",
                        value: choice(),
                        options: select_options,
                        on_change: move |picked: RecompDeleteChoice| choice.set(picked),
                    }
                }
                Button {
                    focus_key: "{KEY}:delete",
                    variant: ButtonVariant::Danger,
                    on_press: delete,
                    {t.t("recomp.image.delete")}
                }
            },
            p { class: "dialog__message", "{message}" }
            if offer.files.len() > 1 {
                p { class: "dialog__message", "{files}" }
            }
        }
    }
}
