//! A game the user added could not start because a PC Saves question is open (core pc_saves): both sides' saves
//! changed since the last copy (Keep this PC's saves / Keep the Emulation folder's copy), the saves are gone from this
//! PC, which copied them before (Restore from the Emulation folder / Start fresh), or another PC's copy looks like this
//! game's ("Use the copy from <PC>?"). Answered, the game starts.

use dioxus::prelude::*;
use playout_shared::api::{LaunchGameOptions, SaveConflictKeep};
use playout_shared::pc_saves::PcSaveView;
use playout_shared::translate_vars;
use playout_shared::types::LaunchError;

use crate::api::client::api;
use crate::i18n::use_t;
use crate::lib::library::display_title;
use crate::lib::pc_saves::pc_save_conflict_text;
use crate::react::{use_effect_with, use_latest};
use crate::rt;
use crate::state::library::use_game;
use crate::state::ui::{ToastKind, UI_STORE};

use super::alive::use_alive;
use super::button::{Button, ButtonVariant};
use super::modal::{Modal, ModalSize};
use super::spinner::{Spinner, SpinnerSize};

/// The user's answer: one of the buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// `api.answerPcSaveCopy(gameId, use)`.
    Copy(bool),
    /// `api.resolvePcSaveConflict(gameId, keep)`.
    Keep(SaveConflictKeep),
}

#[component]
pub fn PcSaveConflictDialog(
    game_id: String,
    error: LaunchError,
    /// The launch option that was being started: started again once the question is answered.
    #[props(default)]
    launch_option_id: Option<String>,
    on_close: EventHandler<()>,
) -> Element {
    let t = use_t();
    let game = use_game(Some(&game_id));
    let mut view = use_signal(|| None::<PcSaveView>);
    let mut busy = use_signal(|| false);
    let title = game
        .as_ref()
        .map(|game| display_title(game))
        .unwrap_or_default();
    let alive = use_alive();
    let latest_close = use_latest(on_close);

    use_effect_with(game_id.clone(), move |game_id| {
        let game_id = game_id.clone();
        // Cancelled by the cleanup (the `cancelled` flag of the original), so it never outlives the component.
        let task = rt::spawn_detached(async move {
            match api().get_pc_saves(&game_id).await {
                Ok(next) => view.set(next),
                Err(err) => tracing::warn!("[playout:pc-saves] getPcSaves failed: {err}"),
            }
        });
        move || task.cancel()
    });

    // A stable handler (the buttons below all send their answer to it).
    let answer = use_callback({
        let t = t.clone();
        let title = title.clone();
        move |answer: Answer| {
            busy.set(true);
            let t = t.clone();
            let title = title.clone();
            let game_id = game_id.clone();
            let launch_option_id = launch_option_id.clone().filter(|id| !id.is_empty());
            let alive = alive.clone();
            rt::spawn_detached(async move {
                let answered = match answer {
                    Answer::Copy(use_) => api().answer_pc_save_copy(&game_id, use_).await,
                    Answer::Keep(keep) => api().resolve_pc_save_conflict(&game_id, keep).await,
                };
                match answered {
                    Ok(next) => {
                        let asks_again = next.conflict.is_some() || next.confirm.is_some();
                        let failed = next.error.clone().filter(|error| !error.is_empty());
                        if alive.get() {
                            view.set(Some(next));
                        }
                        if asks_again {
                            // The next question shows in this dialog.
                        } else if let Some(error) = failed {
                            UI_STORE.toast(
                                &t.tv("pcSaves.status.error", translate_vars! { "error" => error }),
                                Some(ToastKind::Error),
                                None,
                            );
                        } else {
                            if alive.get() {
                                let on_close = latest_close.cloned();
                                on_close.call(());
                            }
                            UI_STORE.toast(
                                &t.tv(
                                    "pcSaves.toasts.resolvedStarting",
                                    translate_vars! { "title" => title },
                                ),
                                None,
                                None,
                            );
                            // A failure arrives as 'launch:error' again (App shows it).
                            rt::spawn_detached(async move {
                                let options = launch_option_id.map(|id| LaunchGameOptions {
                                    launch_option_id: Some(id),
                                    ..Default::default()
                                });
                                if let Err(err) = api().launch_game(&game_id, options).await {
                                    tracing::error!("[playout:pc-saves] launchGame failed: {err}");
                                }
                            });
                        }
                    }
                    Err(err) => {
                        tracing::error!(
                            "[playout:pc-saves] answering the saves question failed: {err}"
                        );
                        UI_STORE.toast(&t.t("pcSaves.toasts.failed"), Some(ToastKind::Error), None);
                    }
                }
                if alive.get() {
                    busy.set(false);
                }
            });
        }
    });

    let view = view();
    let confirm = view.as_ref().and_then(|view| view.confirm.clone());
    let conflict = view.as_ref().and_then(|view| view.conflict.clone());
    let gone = conflict
        .as_ref()
        .is_some_and(|conflict| conflict.gone == Some(true));
    let (heading, message) = if let Some(confirm) = &confirm {
        let copied = if confirm.title.is_empty() {
            &title
        } else {
            &confirm.title
        };
        (
            t.tv(
                "pcSaves.confirm.title",
                translate_vars! { "machine" => &confirm.machine },
            ),
            t.tv(
                "pcSaves.confirm.text",
                translate_vars! { "machine" => &confirm.machine, "title" => copied },
            ),
        )
    } else {
        let key = if gone {
            "pcSaves.conflict.goneTitle"
        } else {
            "pcSaves.conflict.title"
        };
        (
            t.tv(key, translate_vars! { "title" => &title }),
            conflict.as_ref().map_or_else(
                || error.message.clone(),
                |conflict| pc_save_conflict_text(conflict, &t),
            ),
        )
    };
    let preferred = if confirm.is_none() && gone {
        "pc-save-conflict:restore"
    } else {
        "pc-save-conflict:close"
    };
    let is_busy = busy();

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            focus_key: "pc-save-conflict",
            preferred_child_focus_key: preferred.to_string(),
            title: heading,
            subtitle: (!title.is_empty()).then(|| title.clone()),
            on_close,
            footer: rsx! {
                Button { focus_key: "pc-save-conflict:close", on_press: on_close,
                    {t.t("components.launchError.close")}
                }
                if is_busy {
                    Spinner { size: SpinnerSize::Sm }
                }
                if confirm.is_some() {
                    Button {
                        focus_key: "pc-save-conflict:ignore",
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Copy(false)),
                        {t.t("pcSaves.confirm.ignore")}
                    }
                    Button {
                        focus_key: "pc-save-conflict:use",
                        variant: ButtonVariant::Primary,
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Copy(true)),
                        {t.t("pcSaves.confirm.use")}
                    }
                } else if gone {
                    // Restore first, as on the game's page and the recompilation's page; 'fresh' is refused by main
                    // once the saves came back (the two-sided question shows then).
                    Button {
                        focus_key: "pc-save-conflict:restore",
                        variant: ButtonVariant::Primary,
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Keep(SaveConflictKeep::Cloud)),
                        {t.t("pcSaves.conflict.restore")}
                    }
                    Button {
                        focus_key: "pc-save-conflict:fresh",
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Keep(SaveConflictKeep::Fresh)),
                        {t.t("pcSaves.conflict.startFresh")}
                    }
                } else if conflict.is_some() {
                    Button {
                        focus_key: "pc-save-conflict:cloud",
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Keep(SaveConflictKeep::Cloud)),
                        {t.t("pcSaves.conflict.keepCloud")}
                    }
                    Button {
                        focus_key: "pc-save-conflict:local",
                        variant: ButtonVariant::Primary,
                        disabled: is_busy,
                        on_press: move |_: ()| answer.call(Answer::Keep(SaveConflictKeep::Local)),
                        {t.t("pcSaves.conflict.keepLocal")}
                    }
                }
            },
            p { class: "dialog__message", "{message}" }
        }
    }
}
