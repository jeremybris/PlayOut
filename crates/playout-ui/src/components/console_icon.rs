//! A system's picture in Filters > Platform: the port of ConsoleIcon.tsx.

use dioxus::prelude::*;

use crate::icons::Gamepad2;
use crate::lib::console_icons::console_icon;

/// A system's console picture before its name in Filters > Platform (lib/console_icons.rs), or a plain controller for a
/// system without one, so every row lines up.
#[component]
pub fn ConsoleIcon(#[props(into)] system_id: String) -> Element {
    let url = console_icon(Some(&system_id));
    rsx! {
        span { class: "console-icon", aria_hidden: "true",
            if let Some(url) = url {
                img { class: "console-icon__img", src: "{url}", alt: "", draggable: "false" }
            } else {
                Gamepad2 { class: "console-icon__generic" }
            }
        }
    }
}
