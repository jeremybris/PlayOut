//! The "Delete…" control for a disc image or an unpacked game folder a recompilation no longer needs: the port of
//! OriginalImageDelete.tsx.

use dioxus::prelude::*;
use playout_shared::recomp::{RecompDeleteChoice, RecompOriginalImage};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::components::button::Button;
use crate::components::select_field::{SelectField, SelectFieldVariant, SelectOption};
use crate::cx;
use crate::i18n::{self, use_t};
use crate::icons::Trash2;
use crate::lib::ipc_error::ipc_error_message;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::recomp_image::{
    initial_delete_choice, recomp_delete_options, set_recomp_image_asking,
    undismiss_recomp_image_offer,
};
use crate::state::ui::{ToastKind, UI_STORE};

const LOG: Log = create_log("recomp-image-delete");

/// Focus keys of the What to delete dropdown and the Delete… button.
#[derive(Clone, Debug, PartialEq)]
pub struct OriginalImageDeleteFocusKeys {
    pub what: String,
    pub delete: String,
}

/// PORT-NOTE: without the original's `toast` prop, the ui store's own action: it is `UI_STORE.toast` everywhere here.
#[derive(Props, Clone, PartialEq)]
pub struct OriginalImageDeleteProps {
    /// The game whose disc image / unpacked folder may go (the core re-checks everything when the question is
    /// answered).
    #[props(into)]
    pub game_id: String,
    /// The installed recompilation that no longer needs them.
    #[props(into)]
    pub recomp_id: String,
    pub image: RecompOriginalImage,
    pub focus_keys: OriginalImageDeleteFocusKeys,
    #[props(default, into)]
    pub class: Option<String>,
}

/// The "Delete…" control of the Recompilation page and of Settings › Recompilations (the core's recomp image_offer):
/// the What to delete dropdown (shown when both the disc image and the unpacked game folder may go: the image, the
/// folder or both; A / click opens it) and the button that asks through the same question PlayOut asks on its own
/// (RecompImageDialog), opened with that choice. Offered again after Keep it.
#[component]
pub fn OriginalImageDelete(props: OriginalImageDeleteProps) -> Element {
    let OriginalImageDeleteProps {
        game_id,
        recomp_id,
        image,
        focus_keys,
        class,
    } = props;
    let t = use_t();
    let options = recomp_delete_options(image.file_name.as_deref(), image.folder.as_ref());
    let mut picked = use_signal(|| {
        options
            .first()
            .map_or(RecompDeleteChoice::Delete, |option| option.value)
    });
    let choice = initial_delete_choice(&options, Some(picked()));
    let has_file = image
        .file_name
        .as_deref()
        .is_some_and(|name| !name.is_empty());
    let what = image
        .file_name
        .clone()
        .or_else(|| image.folder.as_ref().map(|folder| folder.path.clone()));
    let ask = move |_: ()| ask_delete(&game_id, &recomp_id, choice, what.clone());
    let several = options.len() > 1;
    rsx! {
        div { class: cx!("recomp-file__actions", class),
            if several {
                SelectField {
                    variant: SelectFieldVariant::Pill,
                    label: t.t("recomp.image.whatToDelete"),
                    focus_key: focus_keys.what,
                    value: choice,
                    options: options
                        .into_iter()
                        .map(|option| SelectOption::new(option.value, option.label))
                        .collect::<Vec<_>>(),
                    on_change: move |next: RecompDeleteChoice| picked.set(next),
                }
            }
            Button { focus_key: focus_keys.delete, icon: rsx! { Trash2 {} }, on_press: ask,
                {
                    t.t(
                        if several {
                            "recomp.image.deleteMenu"
                        } else if has_file {
                            "recomp.image.deleteImage"
                        } else {
                            "recomp.image.deleteFolder"
                        },
                    )
                }
            }
        }
    }
}

/// Have the core ask its question about `game_id`'s files, opened with `choice`. `what`: the file or folder, for the
/// message when it could not.
fn ask_delete(game_id: &str, recomp_id: &str, choice: RecompDeleteChoice, what: Option<String>) {
    // Before the ask: the core sends the question (App may open it) before the reply names its key.
    set_recomp_image_asking(recomp_id, Some(choice));
    let game_id = game_id.to_string();
    let recomp_id = recomp_id.to_string();
    rt::spawn_detached(async move {
        let asked = api().ask_recomp_image_delete(&game_id, &recomp_id).await;
        if let Ok(offer) = &asked {
            undismiss_recomp_image_offer(&offer.key, Some(choice));
        }
        set_recomp_image_asking(&recomp_id, None);
        if let Err(err) = asked {
            LOG.error(format_args!("askRecompImageDelete failed: {err}"));
            let error = ipc_error_message(&err);
            let text = match what.filter(|what| !what.is_empty()) {
                Some(what) => i18n::tv(
                    "recomp.image.offerFailed",
                    translate_vars! { "what" => what, "error" => error },
                ),
                None => i18n::tv(
                    "recomp.image.offerFailedIt",
                    translate_vars! { "error" => error },
                ),
            };
            UI_STORE.toast(&text, Some(ToastKind::Error), None);
        }
    });
}
