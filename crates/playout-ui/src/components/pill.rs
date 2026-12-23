use dioxus::prelude::*;

use crate::cx;

/// `PillProps.variant`: glass = blurred translucent material (system bar, quick actions; default), solid = opaque
/// surface (store pill).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PillVariant {
    #[default]
    Glass,
    Solid,
}

impl PillVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            PillVariant::Glass => "glass",
            PillVariant::Solid => "solid",
        }
    }
}

/// `PillProps.size`: sm = 50u store pill, md = 56u quick action (default), lg = 74u system pill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PillSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl PillSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            PillSize::Sm => "sm",
            PillSize::Md => "md",
            PillSize::Lg => "lg",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct PillProps {
    pub children: Element,
    #[props(default)]
    pub variant: PillVariant,
    #[props(default)]
    pub size: PillSize,
    #[props(default)]
    pub class: Option<String>,
    /// The inline style (`style?: CSSProperties`), as CSS text.
    #[props(default)]
    pub style: Option<String>,
    #[props(default)]
    pub role: Option<String>,
    #[props(default)]
    pub aria_label: Option<String>,
}

/// Non-focusable translucent pill container. Put focusable items inside it.
#[component]
pub fn Pill(props: PillProps) -> Element {
    let class = cx!(
        "pill",
        if props.variant == PillVariant::Glass {
            "glass"
        } else {
            "pill--solid"
        },
        (props.size != PillSize::Md).then(|| format!("pill--{}", props.size.as_str())),
        props.class
    );
    rsx! {
        div {
            class: "{class}",
            style: props.style,
            role: props.role,
            aria_label: props.aria_label,
            {props.children}
        }
    }
}

/// Thin vertical separator between pill items (system bar).
#[component]
pub fn PillDivider() -> Element {
    rsx! {
        span { class: "pill__divider", aria_hidden: "true" }
    }
}
