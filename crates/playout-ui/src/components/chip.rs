//! A small tag: the port of Chip.tsx.

use dioxus::prelude::*;

use crate::cx;

#[derive(Props, Clone, PartialEq)]
pub struct ChipProps {
    pub children: Element,
    /// 20u glyph before the text.
    #[props(default)]
    pub icon: Option<Element>,
    /// Accent tint (e.g. "Installed").
    #[props(default)]
    pub accent: bool,
    #[props(default, into)]
    pub class: Option<String>,
    #[props(default, into)]
    pub title: Option<String>,
}

/// Small translucent tag: genre, "37 playing now", status. Not focusable.
#[component]
pub fn Chip(props: ChipProps) -> Element {
    rsx! {
        span {
            class: cx!("chip", props.accent.then_some("chip--accent"), props.class),
            title: props.title,
            if let Some(icon) = props.icon {
                span { class: "chip__icon", {icon} }
            }
            {props.children}
        }
    }
}
