//! The overlay's game actions: the port of overlay/GameActions.tsx.

use std::rc::Rc;

use dioxus::prelude::*;
use playout_shared::translate_vars;

use super::overlay_store::use_overlay_store;
use super::running_game::use_running_game;
use super::shared::close_overlay;
use crate::api::client::api;
use crate::components::button::{Button, ButtonVariant};
use crate::i18n::{use_t, T};
use crate::icons::{ArrowLeft, Home, Square};
use crate::lib::library::display_title;
use crate::lib::log::{create_log, Log};
use crate::rt;
use crate::state::system::use_system_store;
use crate::state::ui::{Modal, ToastKind, UI_STORE};

const LOG: Log = create_log("overlay-actions");

fn show_play_out(t: T) {
    rt::spawn_detached(async move {
        if let Err(err) = api().show_play_out().await {
            LOG.error(format_args!("showPlayOut failed: {err}"));
            UI_STORE.toast(
                &t.t("overlay.game.openPlayOutFailed"),
                Some(ToastKind::Error),
                None,
            );
        }
    });
}

/// Ask, then quit the running game. `title`: the game's own title when PlayOut knows it, else "the game" (whole
/// sentences either way).
fn ask_to_quit(t: &T, title: Option<&str>) {
    let failed = match title {
        Some(title) => t.tv(
            "overlay.game.closeFailed",
            translate_vars! { "title" => title },
        ),
        None => t.t("overlay.game.closeFailedUnknown"),
    };
    let message = match title {
        Some(title) => t.tv(
            "overlay.game.quitMessage",
            translate_vars! { "title" => title },
        ),
        None => t.t("overlay.game.quitMessageUnknown"),
    };
    UI_STORE.open_modal(Modal::Confirm {
        title: t.t("overlay.game.quitTitle"),
        message,
        confirm_label: Some(t.t("overlay.game.quitConfirm")),
        cancel_label: None,
        danger: Some(true),
        option: None,
        on_confirm: Rc::new(move |_checked| {
            let failed = failed.clone();
            rt::spawn_detached(async move {
                let quit = api().quit_running_game().await.unwrap_or_else(|err| {
                    LOG.error(format_args!("quitRunningGame failed: {err}"));
                    false
                });
                if !quit {
                    UI_STORE.toast(&failed, Some(ToastKind::Error), None);
                }
            });
        }),
    });
}

/// "Back to game", "PlayOut" and, while a PlayOut game runs, "Quit game" (asks first).
#[component]
pub fn GameActions(#[props(into)] focus_key: String) -> Element {
    let running = use_system_store(|s| s.running.as_ref().map(|running| running.game_id.clone()));
    let over_game = use_overlay_store(|s| {
        [&s.game_id, &s.program]
            .into_iter()
            .flatten()
            .any(|over| !over.is_empty())
    });
    // The overlay's one game (overlay/running_game.rs): only while the session's game is the one it holds.
    let title = use_running_game()
        .filter(|game| Some(&game.id) == running.as_ref())
        .map(|game| display_title(&game).to_string());
    let t = use_t();

    rsx! {
        div { class: "ov-actions",
            Button {
                focus_key: format!("{focus_key}:back"),
                variant: ButtonVariant::Primary,
                icon: rsx! { ArrowLeft {} },
                on_press: move |_: ()| close_overlay(),
                if running.is_some() || over_game {
                    {t.t("overlay.game.back")}
                } else {
                    {t.t("overlay.game.close")}
                }
            }
            Button {
                focus_key: format!("{focus_key}:playout"),
                icon: rsx! { Home {} },
                on_press: {
                    let t = t.clone();
                    move |_: ()| show_play_out(t.clone())
                },
                "PlayOut"
            }
            if running.is_some() {
                Button {
                    focus_key: format!("{focus_key}:quit"),
                    variant: ButtonVariant::Danger,
                    icon: rsx! { Square {} },
                    on_press: {
                        let t = t.clone();
                        move |_: ()| ask_to_quit(&t, title.as_deref().filter(|title| !title.is_empty()))
                    },
                    {t.t("overlay.game.quit")}
                }
            }
        }
    }
}
