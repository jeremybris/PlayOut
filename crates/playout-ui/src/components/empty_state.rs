//! The "nothing here" block: the port of EmptyState.tsx.

use dioxus::prelude::*;

use crate::cx;

#[derive(Props, Clone, PartialEq)]
pub struct EmptyStateProps {
    /// Large lucide icon above the title.
    #[props(default)]
    pub icon: Option<Element>,
    #[props(into)]
    pub title: String,
    #[props(default, into)]
    pub description: Option<String>,
    /// Usually a `Button`.
    #[props(default)]
    pub action: Option<Element>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Centred "nothing here" block with an optional call to action.
#[component]
pub fn EmptyState(props: EmptyStateProps) -> Element {
    // An empty description counts as none, as in the original.
    let description = props.description.filter(|text| !text.is_empty());
    rsx! {
        div { class: cx!("empty", props.class),
            if let Some(icon) = props.icon {
                span { class: "empty__icon", {icon} }
            }
            div { class: "empty__title", "{props.title}" }
            if let Some(description) = description {
                div { class: "empty__desc", "{description}" }
            }
            if let Some(action) = props.action {
                div { class: "empty__action", {action} }
            }
        }
    }
}
