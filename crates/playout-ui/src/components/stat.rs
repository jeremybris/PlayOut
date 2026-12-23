//! A label over a value: the port of Stat.tsx.

use dioxus::prelude::*;

use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};

#[derive(Props, Clone, PartialEq)]
pub struct StatProps {
    /// Uppercase label: 'TOTAL PLAY TIME' (or its full and short forms, for a row that may be compact).
    pub label: Element,
    /// Big value: '9.4 Hours', '25/40'.
    pub value: Element,
    /// Right of the value (e.g. the achievements chevron).
    #[props(default)]
    pub trailing: Option<Element>,
    /// When given the block is focusable and activates with A / click (achievements list).
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
    #[props(default, into)]
    pub focus_key: Option<String>,
    #[props(default, into)]
    pub class: Option<String>,
}

/// Label-over-value block for action bars (detail panel) and the quick panel.
#[component]
pub fn Stat(props: StatProps) -> Element {
    let pressable = props.on_press.is_some();
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: props.focus_key,
        on_press: props.on_press,
        focusable: Some(pressable),
        scroll: Some(false.into()),
        ..Default::default()
    });
    let control_props = if pressable { control.props } else { Vec::new() };
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: cx!("stat", pressable.then_some("stat--button"), props.class),
            role: pressable.then_some("button"),
            ..control_props,
            span { class: "stat__label", {props.label} }
            span { class: "stat__value",
                {props.value}
                {props.trailing}
            }
        }
    }
}
