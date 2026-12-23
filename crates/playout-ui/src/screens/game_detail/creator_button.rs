//! The developer or publisher on a game page: the port of CreatorButton.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use super::use_tab_choice_active::use_tab_choice_active;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::lib::library_tabs::TabChoice;
use crate::state::library_shown::library_shows_game;
use crate::state::library_tabs::toggle_tab_choice;

/// Which of a game's creators a [`CreatorButton`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CreatorKind {
    Developer,
    Publisher,
}

/// The developer or publisher on a game page (the line under the description): pressed, it is added to the filters of
/// the Library's current tab (with the tab's other filters kept: games by any of its developers, and matching the rest)
/// and the Library opens on that tab; pressed again while the tab has it, only that name goes. Filters > Clear filters
/// lists it too.
#[component]
pub fn CreatorButton(
    kind: CreatorKind,
    #[props(into)] name: String,
    #[props(into)] game_id: String,
    #[props(into)] focus_key: String,
) -> Element {
    let t = use_t();
    let choice = match kind {
        CreatorKind::Developer => TabChoice::Developer { name: name.clone() },
        CreatorKind::Publisher => TabChoice::Publisher { name: name.clone() },
    };
    let active = use_tab_choice_active(&choice);
    let press = use_callback(move |_: ()| {
        toggle_tab_choice(
            &choice,
            &game_id,
            Some(&|view| library_shows_game(&game_id, view)),
        );
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(press),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let title = t.tv(
        if active {
            "gameDetail.chips.removeFilter"
        } else {
            match kind {
                CreatorKind::Developer => "gameDetail.chips.addDeveloper",
                CreatorKind::Publisher => "gameDetail.chips.addPublisher",
            }
        },
        translate_vars! { "name" => &name },
    );
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!("gdetail__creator", active.then_some("gdetail__creator--on")),
            aria_pressed: "{active}",
            title: "{title}",
            ..control.props,
            "{name}"
        }
    }
}
