use std::rc::Rc;

use dioxus::prelude::*;

use crate::cx;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::input::focus::{Direction, FocusDetails};
use crate::react::use_mount;
use crate::spatial::{ArrowPressHandler, FocusHandler};

/// `IconButtonProps.size`: sm = 44u (system pill items), md = 52u (default), lg = 64u.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum IconButtonSize {
    Sm,
    #[default]
    Md,
    Lg,
}

impl IconButtonSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            IconButtonSize::Sm => "sm",
            IconButtonSize::Md => "md",
            IconButtonSize::Lg => "lg",
        }
    }
}

/// `IconButtonProps.variant`: solid = control fill (default), glass = translucent surface (modal header), ghost =
/// transparent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum IconButtonVariant {
    #[default]
    Solid,
    Glass,
    Ghost,
}

impl IconButtonVariant {
    pub const fn as_str(self) -> &'static str {
        match self {
            IconButtonVariant::Solid => "solid",
            IconButtonVariant::Glass => "glass",
            IconButtonVariant::Ghost => "ghost",
        }
    }
}

/// `IconButtonProps.shape`: round (default) or square with 12u corners (detail action bar).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum IconButtonShape {
    #[default]
    Round,
    Square,
}

#[derive(Props, Clone, PartialEq)]
pub struct IconButtonProps {
    /// The glyph (a lucide icon element).
    pub icon: Element,
    /// Required: icon-only controls need a name for assistive tech and tooltips.
    pub aria_label: String,
    /// Optional caption chip rendered next to the button.
    #[props(default)]
    pub label: Option<String>,
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
    #[props(default)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub size: IconButtonSize,
    #[props(default)]
    pub variant: IconButtonVariant,
    #[props(default)]
    pub shape: IconButtonShape,
    /// Accent-coloured glyph, e.g. favourite on. `None`: not a toggle (no `aria-pressed`).
    #[props(default)]
    pub active: Option<bool>,
    #[props(default)]
    pub disabled: bool,
    #[props(default)]
    pub auto_focus: bool,
    #[props(default)]
    pub on_focus: Option<EventHandler<()>>,
    /// Arrow press while focused; return false to keep the focus engine from moving.
    #[props(default)]
    pub on_arrow_press: Option<Callback<Direction, bool>>,
    #[props(default)]
    pub class: Option<String>,
}

/// `onFocus ? () => onFocus() : undefined`, as the focus engine takes it.
pub(super) fn focus_handler(on_focus: Option<EventHandler<()>>) -> Option<FocusHandler> {
    on_focus.map(|on_focus| -> FocusHandler { Rc::new(move |_layout, _details| on_focus.call(())) })
}

/// An `onArrowPress` prop, as the focus engine takes it.
pub(super) fn arrow_press_handler(
    on_arrow_press: Option<Callback<Direction, bool>>,
) -> Option<ArrowPressHandler> {
    on_arrow_press.map(|on_arrow_press| -> ArrowPressHandler {
        Rc::new(move |direction, _details| on_arrow_press.call(direction))
    })
}

/// Round focusable icon button.
#[component]
pub fn IconButton(props: IconButtonProps) -> Element {
    let IconButtonProps {
        icon,
        aria_label,
        label,
        on_press,
        focus_key,
        size,
        variant,
        shape,
        active,
        disabled,
        auto_focus,
        on_focus,
        on_arrow_press,
        class,
    } = props;
    // An empty label counted as none (`if (!label)`).
    let caption = label.clone().filter(|label| !label.is_empty());
    let control = use_focusable_control(FocusableControlOptions {
        focus_key,
        on_press,
        disabled: Some(disabled),
        on_focus: focus_handler(on_focus),
        on_arrow_press: arrow_press_handler(on_arrow_press),
        ..Default::default()
    });
    let focus_self = control.focus_self;
    use_mount(move || {
        if auto_focus {
            focus_self.call(FocusDetails::default());
        }
    });
    let button_class = cx!(
        "icon-btn",
        (size != IconButtonSize::Md).then(|| format!("icon-btn--{}", size.as_str())),
        (variant != IconButtonVariant::Solid).then(|| format!("icon-btn--{}", variant.as_str())),
        (shape == IconButtonShape::Square).then_some("icon-btn--square"),
        (active == Some(true)).then_some("icon-btn--active"),
        if caption.is_none() {
            class.clone()
        } else {
            None
        }
    );
    let title = label.unwrap_or_else(|| aria_label.clone());
    let button = rsx! {
        button {
            "data-ref": "{control.node}",
            r#type: "button",
            class: "{button_class}",
            aria_label: "{aria_label}",
            "aria-pressed": active.map(|active| if active { "true" } else { "false" }),
            title: "{title}",
            disabled,
            ..control.props,
            {icon}
        }
    };
    match caption {
        None => button,
        Some(caption) => {
            let wrap_class = cx!("icon-btn-wrap", class);
            rsx! {
                span { class: "{wrap_class}",
                    {button}
                    span { class: "icon-btn__label", "{caption}" }
                }
            }
        }
    }
}
