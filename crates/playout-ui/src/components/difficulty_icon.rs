//! A level's picture in Filters > Difficulty: the port of DifficultyIcon.tsx.

use dioxus::prelude::*;
use playout_shared::difficulty::is_tools_difficulty;

use crate::lib::difficulty_icons::difficulty_icon;

/// A Filters > Difficulty level's picture before its name (lib/difficulty_icons.rs), in the box Platform's console
/// pictures use so the rows line up; nothing for a level without one, nor for the N/A (Tools) label (no level).
#[component]
pub fn DifficultyIcon(#[props(into)] difficulty_id: String) -> Element {
    let url = if is_tools_difficulty(&difficulty_id) {
        None
    } else {
        difficulty_icon(Some(&difficulty_id))
    };
    let Some(url) = url else {
        return rsx! {};
    };
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            img { class: "console-icon__img", src: "{url}", alt: "", draggable: "false" }
        }
    }
}
