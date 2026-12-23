//! A hairline: the port of Divider.tsx.

use dioxus::prelude::*;

use crate::cx;

#[derive(Props, Clone, PartialEq)]
pub struct DividerProps {
    /// 1u wide, 52u tall line for action bars (default: full-width horizontal rule).
    #[props(default)]
    pub vertical: bool,
    /// Brighter line (30 % white).
    #[props(default)]
    pub strong: bool,
    /// No margin.
    #[props(default)]
    pub tight: bool,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Hairline separator.
#[component]
pub fn Divider(props: DividerProps) -> Element {
    rsx! {
        div {
            class: cx!(
                "divider",
                props.vertical.then_some("divider--vertical"),
                props.strong.then_some("divider--strong"),
                props.tight.then_some("divider--tight"),
                props.class
            ),
            role: "separator",
            aria_orientation: if props.vertical { "vertical" } else { "horizontal" },
        }
    }
}
