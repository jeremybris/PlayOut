//! An era's picture in Filters > Release: the port of EraIcon.tsx.

use dioxus::prelude::*;

use crate::lib::era_icons::era_icon;

/// A Filters > Release era's picture before its name (lib/era_icons.rs), in the box Platform's console pictures use so
/// the rows line up; nothing for an era without one.
#[component]
pub fn EraIcon(#[props(into)] era_id: String) -> Element {
    let Some(url) = era_icon(Some(&era_id)) else {
        return rsx! {};
    };
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            img { class: "console-icon__img", src: "{url}", alt: "", draggable: "false" }
        }
    }
}
