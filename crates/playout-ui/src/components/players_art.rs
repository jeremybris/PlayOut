use dioxus::prelude::*;

use crate::icons::Gamepad2;

/// A controller with a player count above it ("4", "3-4", "5+"), as the game page's players badge draws it.
#[component]
pub fn PlayersArt(count: String) -> Element {
    rsx! {
        span { class: "players-art", aria_hidden: "true",
            span { class: "players-art__count", "{count}" }
            Gamepad2 { class: "players-art__icon" }
        }
    }
}
