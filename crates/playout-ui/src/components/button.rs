//! The focusable push button: the port of Button.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::input::focus::{FocusDetails, FocusHandler};
use crate::react::*;

/// `ButtonProps.variant`: primary = accent fill, secondary = control fill (default), ghost = transparent,
/// danger = red.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    Primary,
    #[default]
    Secondary,
    Ghost,
    Danger,
}

impl ButtonVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            ButtonVariant::Primary => "primary",
            ButtonVariant::Secondary => "secondary",
            ButtonVariant::Ghost => "ghost",
            ButtonVariant::Danger => "danger",
        }
    }
}

/// `ButtonProps.size`: lg = Play-sized (76u).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ButtonSize {
    #[default]
    Md,
    Lg,
}

impl ButtonSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            ButtonSize::Md => "md",
            ButtonSize::Lg => "lg",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct ButtonProps {
    /// The label. `None` (no children at the call site) draws no label box, as `undefined` did.
    #[props(default)]
    pub children: Option<Element>,
    #[props(default)]
    pub variant: ButtonVariant,
    #[props(default)]
    pub size: ButtonSize,
    /// Icon slot before the label (24u).
    #[props(default)]
    pub icon: Option<Element>,
    #[props(default)]
    pub icon_right: Option<Element>,
    /// A / Enter / click / tap.
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
    #[props(default, into)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub disabled: bool,
    /// Take focus when mounted.
    #[props(default)]
    pub auto_focus: bool,
    #[props(default)]
    pub on_focus: Option<EventHandler<()>>,
    #[props(default, into)]
    pub class: Option<String>,
    /// An inline style, as CSS text (`"--w: 12rem;"`).
    #[props(default, into)]
    pub style: Option<String>,
    #[props(default, into)]
    pub title: Option<String>,
    /// `'aria-label'`.
    #[props(default, into)]
    pub aria_label: Option<String>,
    /// `'aria-disabled'`: looks and reads as disabled but stays focusable (a busy button the D-pad must still reach).
    #[props(default)]
    pub aria_disabled: Option<bool>,
}

/// Focusable push button.
#[component]
pub fn Button(props: ButtonProps) -> Element {
    let control = use_focusable_control(FocusableControlOptions {
        focus_key: props.focus_key,
        on_press: props.on_press,
        disabled: Some(props.disabled),
        on_focus: props.on_focus.map(|on_focus| {
            let handler: FocusHandler = Rc::new(move |_layout, _details| on_focus.call(()));
            handler
        }),
        ..Default::default()
    });
    let focus_self = control.focus_self;
    let auto_focus = props.auto_focus;
    // On mount only.
    use_mount(move || {
        if auto_focus {
            focus_self.call(FocusDetails::default());
        }
    });
    rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: cx!(
                "btn",
                format!("btn--{}", props.variant.as_str()),
                (props.size == ButtonSize::Lg).then_some("btn--lg"),
                props.disabled.then_some("btn--disabled"),
                props.class
            ),
            style: props.style,
            disabled: props.disabled,
            title: props.title,
            aria_label: props.aria_label,
            aria_disabled: props.aria_disabled.map(|disabled| disabled.to_string()),
            ..control.props,
            if let Some(icon) = props.icon {
                span { class: "btn__icon", {icon} }
            }
            if let Some(children) = props.children {
                span { class: "btn__label", {children} }
            }
            if let Some(icon_right) = props.icon_right {
                span { class: "btn__icon", {icon_right} }
            }
        }
    }
}
