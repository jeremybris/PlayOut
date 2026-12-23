use dioxus::prelude::*;

use crate::cx;
use crate::dom::ScrollLogicalPosition;
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::hooks::use_scroll_into_view::ScrollIntoViewOptions;
use crate::input::focus::{Direction, FocusDetails};
use crate::react::use_mount;

use super::icon_button::{arrow_press_handler, focus_handler};

#[derive(Props, Clone, PartialEq)]
pub struct MenuProps {
    pub children: Element,
    #[props(default)]
    pub class: Option<String>,
    #[props(default)]
    pub aria_label: Option<String>,
}

/// Vertical list container for MenuItems (power menu, context menus, settings nav). Not focusable itself.
#[component]
pub fn Menu(props: MenuProps) -> Element {
    let class = cx!("menu", props.class);
    rsx! {
        div { class: "{class}", role: "menu", aria_label: props.aria_label, {props.children} }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct MenuItemProps {
    pub label: String,
    /// A picture shown in place of the label's words (the label is then what assistive tech reads).
    #[props(default)]
    pub art: Option<Element>,
    /// 24u glyph before the label.
    #[props(default)]
    pub icon: Option<Element>,
    /// Right-aligned extra (a value, a chevron, a Chip).
    #[props(default)]
    pub trailing: Option<Element>,
    /// Red text for destructive rows.
    #[props(default)]
    pub danger: bool,
    /// Highlighted as the current selection (settings nav).
    #[props(default)]
    pub selected: bool,
    #[props(default)]
    pub on_press: Option<EventHandler<()>>,
    #[props(default)]
    pub on_focus: Option<EventHandler<()>>,
    /// Return false to consume the direction (a row that opens or closes a sub-menu sideways).
    #[props(default)]
    pub on_arrow_press: Option<Callback<Direction, bool>>,
    #[props(default)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub disabled: bool,
    #[props(default)]
    pub auto_focus: bool,
    #[props(default)]
    pub class: Option<String>,
    /// A right click on the row (Filters > Custom: a filter's edit actions).
    #[props(default)]
    pub on_context_menu: Option<EventHandler<MouseEvent>>,
}

/// One focusable 56u row of a Menu.
#[component]
pub fn MenuItem(props: MenuItemProps) -> Element {
    let MenuItemProps {
        label,
        art,
        icon,
        trailing,
        danger,
        selected,
        on_press,
        on_focus,
        on_arrow_press,
        focus_key,
        disabled,
        auto_focus,
        class,
        on_context_menu,
    } = props;
    let control = use_focusable_control(FocusableControlOptions {
        focus_key,
        on_press,
        disabled: Some(disabled),
        on_focus: focus_handler(on_focus),
        on_arrow_press: arrow_press_handler(on_arrow_press),
        scroll: Some(
            ScrollIntoViewOptions {
                inline: Some(ScrollLogicalPosition::Nearest),
                block: Some(ScrollLogicalPosition::Nearest),
                ..Default::default()
            }
            .into(),
        ),
        ..Default::default()
    });
    let focus_self = control.focus_self;
    use_mount(move || {
        if auto_focus {
            focus_self.call(FocusDetails::default());
        }
    });
    let class = cx!(
        "menu__item",
        danger.then_some("menu__item--danger"),
        selected.then_some("menu__item--selected"),
        disabled.then_some("control--disabled"),
        class
    );
    rsx! {
        div {
            "data-ref": "{control.node}",
            class: "{class}",
            role: "menuitem",
            "aria-disabled": disabled.then_some("true"),
            "aria-current": selected.then_some("true"),
            oncontextmenu: move |event: MouseEvent| {
                if let Some(on_context_menu) = on_context_menu {
                    on_context_menu.call(event);
                }
            },
            ..control.props,
            {icon}
            if let Some(art) = art {
                span { class: "u-grow menu__item-art", role: "img", aria_label: "{label}", {art} }
            } else {
                span { class: "u-grow u-truncate", "{label}" }
            }
            {trailing}
        }
    }
}
