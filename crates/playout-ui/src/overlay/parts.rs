//! The overlay panel's building blocks: the port of overlay/parts.tsx.

use dioxus::prelude::*;
use playout_shared::translate_vars;

use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;

/// A titled block of the overlay panel (the uppercase label style of Settings' sections).
#[component]
pub fn OverlayGroup(
    #[props(default, into)] title: Option<String>,
    /// Right of the title (a count, a small button).
    #[props(default)]
    aside: Option<Element>,
    children: Element,
    #[props(default, into)] class: Option<String>,
) -> Element {
    let title = title.filter(|title| !title.is_empty());
    rsx! {
        section { class: cx!("ov-group", class),
            if title.is_some() || aside.is_some() {
                div { class: "ov-group__head",
                    if let Some(title) = title {
                        h3 { class: "ov-group__title", "{title}" }
                    }
                    if let Some(aside) = aside {
                        {aside}
                    }
                }
            }
            {children}
        }
    }
}

/// A selectable card (power profiles): title, one detail line, the selected state.
#[component]
pub fn ChoiceCard(
    #[props(into)] focus_key: String,
    #[props(default)] icon: Option<Element>,
    #[props(into)] title: String,
    #[props(into)] detail: String,
    selected: bool,
    on_press: EventHandler<()>,
) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!("ov-card", selected.then_some("ov-card--on")),
            role: "radio",
            aria_checked: "{selected}",
            ..control.props,
            if let Some(icon) = icon {
                span { class: "ov-card__icon", {icon} }
            }
            span { class: "ov-card__title u-truncate", "{title}" }
            span { class: "ov-card__detail", "{detail}" }
        }
    }
}

/// A filter chip (All / Display / Sound / System).
#[component]
pub fn FilterChip(
    #[props(into)] focus_key: String,
    #[props(into)] label: String,
    selected: bool,
    on_press: EventHandler<()>,
) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: Some(on_press),
        ..Default::default()
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!("ov-chip", selected.then_some("ov-chip--on")),
            aria_pressed: "{selected}",
            ..control.props,
            "{label}"
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct QuickTileProps {
    #[props(into)]
    pub focus_key: String,
    pub icon: Element,
    #[props(into)]
    pub label: String,
    #[props(into)]
    pub value: String,
    #[props(default, into)]
    pub detail: Option<String>,
    /// 0-100: draws a thin usage bar.
    #[props(default)]
    pub meter: Option<f64>,
    /// A switch tile: on (true) or off (false); draws the pill and sets aria-pressed.
    #[props(default)]
    pub toggled: Option<bool>,
    #[props(default)]
    pub disabled: bool,
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
}

/// A quick tile: icon, label and value. Focusable even without an action, so the gamepad can scroll the panel down to
/// read it; with `on_press` it opens something (a drawer of display modes) or, with `toggled`, switches something on
/// or off (drawn as an on/off pill). A `disabled` tile stays focusable so its `detail` (the reason) can be read, and
/// pressing it does nothing.
#[component]
pub fn QuickTile(props: QuickTileProps) -> Element {
    let QuickTileProps {
        focus_key,
        icon,
        label,
        value,
        detail,
        meter,
        toggled,
        disabled,
        on_press,
    } = props;
    let press = on_press.filter(|_| !disabled);
    let t = use_t();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: Some(focus_key),
        on_press: press,
        ..Default::default()
    });
    let detail = detail.filter(|detail| !detail.is_empty());
    let aria_label = match &detail {
        Some(detail) => t.tv(
            "overlay.quick.tileDetail",
            translate_vars! { "label" => &label, "value" => &value, "detail" => detail },
        ),
        None => t.tv(
            "overlay.quick.tile",
            translate_vars! { "label" => &label, "value" => &value },
        ),
    };
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "ov-tile",
                press.is_some().then_some("ov-tile--action"),
                toggled.is_some().then_some("ov-tile--toggle"),
                disabled.then_some("ov-tile--disabled")
            ),
            aria_label: "{aria_label}",
            aria_pressed: toggled.map(|on| on.to_string()),
            aria_disabled: disabled.then_some("true"),
            ..control.props,
            span { class: "ov-tile__icon", {icon} }
            if let Some(on) = toggled {
                span {
                    class: cx!("ov-tile__pill", on.then_some("ov-tile__pill--on")),
                    aria_hidden: "true",
                    span {}
                }
            }
            span { class: "ov-tile__label u-truncate", "{label}" }
            span { class: "ov-tile__value u-truncate", "{value}" }
            if let Some(detail) = detail {
                span { class: "ov-tile__detail u-truncate", "{detail}" }
            }
            if let Some(meter) = meter {
                span { class: "ov-tile__meter", aria_hidden: "true",
                    span { width: "{meter.max(0.0).min(100.0)}%" }
                }
            }
        }
    }
}
