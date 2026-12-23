//! "How do you want to start <game>?": the launch chooser Play opens for a game with more than one way to start and no
//! remembered choice (state/launch.rs press_play; shared launch_options). A starts the focused option, B cancels,
//! Y starts it and remembers it ("Always use this"). Ordinary PlayOut UI shown before the launch: nothing is
//! injected into the game, so it is safe for games with anti-cheat.

use std::cell::Cell;

use dioxus::prelude::*;
use playout_shared::launch_options::{play_choices, remembered_choice};
use playout_shared::translate_vars;

use crate::api::client::api;
use crate::hooks::use_action_handlers::use_action_handlers;
use crate::i18n::use_t;
use crate::icons::Play;
use crate::input::actions::{ActionHandlers, ButtonAction};
use crate::input::focus::get_current_focus_key;
use crate::lib::hint_button::HintButton;
use crate::lib::launch_options::{option_description, option_label};
use crate::lib::library::display_title;
use crate::react::use_latest;
use crate::rt;
use crate::state::launch::{start_launch, LaunchChoice};
use crate::state::library::{use_game, LIBRARY_STORE};
use crate::state::ui::{ToastKind, UI_STORE};
use crate::window_local::WindowLocal;

use super::alive::use_alive;
use super::button_hints::{ButtonHints, Hint};
use super::chip::Chip;
use super::menu_item::{Menu, MenuItem};
use super::modal::{action_handler, Modal, ModalSize};
use super::toggle::Toggle;

/// A fresh focus key per opening, so the rows open on the remembered option, never on the row used last time.
static OPENINGS: WindowLocal<Cell<u32>> = WindowLocal::new(|| Cell::new(0));

fn next_focus_key() -> String {
    let opening = OPENINGS.get() + 1;
    OPENINGS.set(opening);
    format!("launchchooser-{opening}")
}

#[component]
pub fn LaunchChooser(game_id: String, on_close: EventHandler<()>) -> Element {
    let t = use_t();
    let focus_key = use_hook(next_focus_key);
    let game = use_game(Some(&game_id));
    let choices = game
        .as_ref()
        .map(|game| play_choices(game))
        .unwrap_or_default();
    let remembered_id = game
        .as_ref()
        .and_then(|game| remembered_choice(game))
        .map(|option| option.id);
    let initial_id = remembered_id
        .clone()
        .or_else(|| choices.first().map(|option| option.id.clone()));
    let mut always = use_signal(|| false);
    let mut busy = use_signal(|| false);
    let alive = use_alive();
    let latest_close = use_latest(on_close);

    let start = use_callback({
        let t = t.clone();
        let game = game.clone();
        move |(option_id, remember): (String, bool)| {
            let Some(game) = game.clone() else { return };
            if *busy.peek() {
                return;
            }
            busy.set(true);
            let t = t.clone();
            let alive = alive.clone();
            rt::spawn_detached(async move {
                if remember {
                    match api().set_launch_default(&game.id, Some(&option_id)).await {
                        Ok(updated) => LIBRARY_STORE.apply_game(updated),
                        Err(err) => {
                            tracing::warn!(
                                "[playout:launch-chooser] setLaunchDefault failed: {err}"
                            );
                            UI_STORE.toast(
                                &t.t("gameDetail.launchChooser.rememberFailed"),
                                Some(ToastKind::Error),
                                None,
                            );
                        }
                    }
                }
                if alive.get() {
                    let on_close = latest_close.cloned();
                    on_close.call(());
                }
                start_launch(
                    &game,
                    Some(LaunchChoice {
                        launch_option_id: Some(option_id),
                        ..Default::default()
                    }),
                )
                .await;
            });
        }
    });

    let Some(game) = game else {
        return rsx! {};
    };
    let title = t.tv(
        "gameDetail.launchChooser.title",
        translate_vars! { "title" => display_title(&game) },
    );
    let option_ids: Vec<String> = choices.iter().map(|option| option.id.clone()).collect();
    let hints = vec![
        Hint {
            button: HintButton::A,
            label: t.t("gameDetail.launchChooser.hints.launch"),
        },
        Hint {
            button: HintButton::B,
            label: t.t("gameDetail.launchChooser.hints.cancel"),
        },
        Hint {
            button: HintButton::Y,
            label: t.t("gameDetail.launchChooser.hints.always"),
        },
    ];
    let row_prefix = format!("{focus_key}:opt:");
    let preferred_child_focus_key =
        format!("{row_prefix}{}", initial_id.as_deref().unwrap_or_default());
    let menu_label = title.clone();
    let is_busy = busy();

    rsx! {
        Modal {
            size: ModalSize::Dialog,
            narrow: true,
            hide_close: true,
            focus_key: focus_key.clone(),
            preferred_child_focus_key,
            title,
            on_close,
            footer: rsx! { ButtonHints { hints } },
            ChooserActions {
                on_y: {
                    let row_prefix = row_prefix.clone();
                    move |_: ()| {
                        // The row the controller is on (Y on the "Always use this" switch: the first, or remembered,
                        // option).
                        let key = get_current_focus_key().unwrap_or_default();
                        let id = match key.strip_prefix(row_prefix.as_str()) {
                            Some(id) => Some(id.to_string()),
                            None => initial_id.clone(),
                        };
                        if let Some(id) = id.filter(|id| option_ids.contains(id)) {
                            start.call((id, true));
                        }
                    }
                },
            }
            div { class: "u-stack u-gap-3",
                // PORT-NOTE: Dioxus renders the components directly inside one element last to first
                // (`VNode::load_placeholders`), but the roots of a fragment first to last, as React's children did. The
                // focus engine settles ties by document order, which it asks the page for; without a page (a test) it
                // goes by render order, and Down from the first row would land on the switch.
                {
                    rsx! {
                        Menu { aria_label: menu_label,
                            for option in choices {
                                MenuItem {
                                    key: "{option.id}",
                                    focus_key: format!("{row_prefix}{}", option.id),
                                    icon: rsx! { Play {} },
                                    label: option_label(&game, &option, &t),
                                    trailing: {
                                        let description = option_description(&game, &option, &t);
                                        let is_remembered = remembered_id.as_deref() == Some(option.id.as_str());
                                        rsx! {
                                            if !description.is_empty() {
                                                span { class: "u-caption u-secondary u-truncate", "{description}" }
                                            }
                                            if is_remembered {
                                                Chip { {t.t("gameDetail.launchChooser.remembered")} }
                                            }
                                        }
                                    },
                                    disabled: is_busy,
                                    on_press: {
                                        let id = option.id.clone();
                                        move |_: ()| start.call((id.clone(), always()))
                                    },
                                }
                            }
                        }
                        Toggle {
                            focus_key: "{focus_key}:always",
                            label: t.t("gameDetail.launchChooser.always"),
                            checked: always(),
                            on_change: move |checked: bool| always.set(checked),
                        }
                        p { class: "u-caption u-secondary", {t.t("gameDetail.launchChooser.resetNote")} }
                    }
                }
            }
        }
    }
}

/// Y on the chooser's own layer (inside the Modal): start the focused option and remember it.
#[component]
fn ChooserActions(on_y: EventHandler<()>) -> Element {
    let latest = use_latest(on_y);
    use_action_handlers(
        [(
            ButtonAction::Y,
            action_handler(move || {
                let on_y = latest.cloned();
                on_y.call(());
            }),
        )]
        .into_iter()
        .collect::<ActionHandlers>(),
        None,
    );
    rsx! {}
}
