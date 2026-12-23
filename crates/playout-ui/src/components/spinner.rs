//! The progress ring: the port of Spinner.tsx.

use dioxus::prelude::*;

use crate::cx;
use crate::i18n::use_t;

/// `SpinnerProps.size`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SpinnerSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl SpinnerSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            SpinnerSize::Sm => "sm",
            SpinnerSize::Md => "md",
            SpinnerSize::Lg => "lg",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct SpinnerProps {
    #[props(default)]
    pub size: SpinnerSize,
    /// Text next to the ring.
    #[props(default, into)]
    pub label: Option<String>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Indeterminate progress ring.
#[component]
pub fn Spinner(props: SpinnerProps) -> Element {
    let t = use_t();
    let size = props.size;
    let aria_label = props
        .label
        .clone()
        .unwrap_or_else(|| t.t("components.spinner.loading"));
    let label = props.label.filter(|label| !label.is_empty());
    rsx! {
        span {
            class: cx!(
                "spinner",
                (size != SpinnerSize::Md).then(|| format!("spinner--{}", size.as_str())),
                props.class
            ),
            role: "status",
            aria_label: "{aria_label}",
            span { class: "spinner__ring", aria_hidden: "true" }
            if let Some(label) = label {
                span { "{label}" }
            }
        }
    }
}
