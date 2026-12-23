//! The settings-row switch: the port of Toggle.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use super::option_menus::use_option_menus;
use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::input::focus::{ArrowPressHandler, Direction};
use crate::react::*;

#[derive(Props, Clone, PartialEq)]
pub struct ToggleProps {
    #[props(into)]
    pub label: String,
    #[props(default, into)]
    pub description: Option<String>,
    /// 24u glyph left of the label.
    #[props(default)]
    pub icon: Option<Element>,
    pub checked: bool,
    pub on_change: EventHandler<bool>,
    #[props(default, into)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub disabled: bool,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Settings-row switch. A / Enter / click flip it; left turns it off and right turns it on (consumed only
/// when the state actually changes, so focus still leaves the row at the ends). In the Settings menu left / right only
/// move the focus (components/option_menus.rs).
#[component]
pub fn Toggle(props: ToggleProps) -> Element {
    let ToggleProps {
        checked, disabled, ..
    } = props;
    let latest = use_latest((checked, props.on_change));
    let on_press = use_callback(move |_: ()| {
        let (checked, on_change) = latest();
        on_change.call(!checked);
    });
    let in_settings = use_option_menus();
    let on_arrow_press: ArrowPressHandler = Rc::new(move |direction, _details| {
        if in_settings {
            return true;
        }
        let next = match direction {
            Direction::Right => true,
            Direction::Left => false,
            Direction::Up | Direction::Down => return true,
        };
        let (checked, on_change) = latest();
        if next == checked {
            return true;
        }
        on_change.call(next);
        false
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: props.focus_key,
        disabled: Some(disabled),
        on_press: Some(on_press),
        on_arrow_press: Some(on_arrow_press),
        ..Default::default()
    });
    let description = props.description.filter(|text| !text.is_empty());
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!(
                "control",
                "toggle",
                checked.then_some("toggle--on"),
                disabled.then_some("control--disabled"),
                props.class
            ),
            role: "switch",
            aria_checked: "{checked}",
            aria_label: "{props.label}",
            aria_disabled: disabled.then_some("true"),
            ..control.props,
            if let Some(icon) = props.icon {
                span { class: "control__icon", {icon} }
            }
            div { class: "control__text",
                span { class: "control__label", "{props.label}" }
                if let Some(description) = description {
                    span { class: "control__desc", "{description}" }
                }
            }
            div { class: "control__body",
                span { class: "toggle__switch", aria_hidden: "true",
                    span { class: "toggle__knob" }
                }
            }
        }
    }
}
