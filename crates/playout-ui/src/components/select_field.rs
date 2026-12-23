use std::fmt::Display;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::cx;
use crate::dom::{self, use_node_ref, ListenOptions, NodeRef};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::hooks::use_focusable_control::{use_focusable_control, FocusableControlOptions};
use crate::i18n::use_t;
use crate::icons::{ArrowDown, ArrowUp, Check, ChevronDown, ChevronLeft, ChevronRight};
use crate::input::actions::{ActionHandlers, ButtonAction};
use crate::input::focus::{Direction, FocusContext};
use crate::lib::popup_openers::register_popup_opener;
use crate::portal::Portal;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_latest, use_mount, use_ref};
use crate::rt;
use crate::spatial::ArrowPressHandler;

use super::menu_item::{Menu, MenuItem};
use super::modal::action_handler;
use super::select_menu_placement::{place_select_menu, SelectMenuPlacement};

/// `T extends string`: a value of the field's own string enum, or a `String`.
pub trait SelectValue: Clone + PartialEq + Display + 'static {}
impl<T: Clone + PartialEq + Display + 'static> SelectValue for T {}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectOption<T = String> {
    pub value: T,
    pub label: String,
    /// Row variant: a picture shown for the option in place of its text (`label` is what assistive tech reads).
    pub art: Option<Element>,
    /// Pill variant's menu: an icon left of the option's name (the Sort menu's).
    pub icon: Option<Element>,
}

impl<T> SelectOption<T> {
    /// An option with neither a picture nor an icon.
    pub fn new(value: T, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
            art: None,
            icon: None,
        }
    }
}

/// `SelectFieldProps.variant`.
///
/// row (default) = settings row with the label, the value and previous/next arrows; left/right cycle the
/// options and are consumed so focus stays on the row, A / Enter / click advances.
/// pill = a compact pill showing only the value and a chevron (the label names it for assistive tech);
/// A / Enter / click opens an anchored popup list of the options, left/right move to the neighbouring control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SelectFieldVariant {
    #[default]
    Row,
    Pill,
}

/// `SelectFieldProps.direction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectFieldDirection {
    Down,
    Up,
}

#[derive(Props, Clone, PartialEq)]
pub struct SelectFieldProps<T: SelectValue> {
    pub label: String,
    #[props(default)]
    pub description: Option<String>,
    /// 24u glyph left of the label.
    #[props(default)]
    pub icon: Option<Element>,
    /// Shown beside the chosen option's text (a platform's badge).
    #[props(default)]
    pub value_icon: Option<Element>,
    pub value: T,
    pub options: Vec<SelectOption<T>>,
    pub on_change: EventHandler<T>,
    #[props(default)]
    pub focus_key: Option<String>,
    #[props(default)]
    pub disabled: bool,
    /// Row variant: wrap around at the ends (default true).
    #[props(default = true)]
    pub wrap: bool,
    #[props(default)]
    pub variant: SelectFieldVariant,
    /// Pill only: the picked option carries a down or up arrow (its direction) instead of a tick, and picking it again
    /// calls `on_change` with the same value, which the caller turns into a reversal (the Library's sort).
    #[props(default)]
    pub direction: Option<SelectFieldDirection>,
    #[props(default)]
    pub class: Option<String>,
}

/// Where `delta` leads from the option at `index` of `count`; `None` when it stays there.
fn next_index(index: usize, count: usize, delta: i64, wrap: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count as i64 - 1;
    let mut next = index as i64 + delta;
    if next < 0 {
        next = if wrap { last } else { 0 };
    }
    if next > last {
        next = if wrap { 0 } else { last };
    }
    (next != index as i64).then_some(next as usize)
}

/// Option picker. As a settings row, left/right (or the arrow buttons) cycle through `options` and A /
/// Enter advances to the next one. As a pill (the Library header), activation opens a popup list below the
/// pill (its own focus and action layer, like the Play menu) and the arrows are left to spatial navigation.
#[component]
pub fn SelectField<T: SelectValue>(props: SelectFieldProps<T>) -> Element {
    let SelectFieldProps {
        label,
        description,
        icon,
        value_icon,
        value,
        options,
        on_change,
        focus_key,
        disabled,
        wrap,
        variant,
        direction,
        class,
    } = props;
    let t = use_t();
    let latest = use_latest((value.clone(), options.clone(), on_change, wrap, variant));
    // The pill's popup, anchored to the pill element (set when it opens).
    let mut menu_anchor = use_signal(|| None::<NodeRef>);
    let menu_open = menu_anchor.read().is_some();

    let step = move |delta: i64| -> bool {
        let (current, list, change, around, _) = latest.cloned();
        let index = list.iter().position(|o| o.value == current).unwrap_or(0);
        let Some(next) = next_index(index, list.len(), delta, around) else {
            return false;
        };
        change.call(list[next].value.clone());
        true
    };

    // The control's element: made by the hook below, which takes the handler that needs it.
    let mut own_node = use_ref(|| None::<NodeRef>);
    let on_press = use_callback(move |_: ()| {
        if latest.cloned().4 == SelectFieldVariant::Pill {
            menu_anchor.set(own_node.cloned());
        } else {
            step(1);
        }
    });
    let on_arrow_press: ArrowPressHandler = Rc::new(move |direction, _details| {
        if !matches!(direction, Direction::Left | Direction::Right) {
            return true;
        }
        // The pill sits in a horizontal header: let the focus engine move to the neighbouring control.
        if latest.cloned().4 == SelectFieldVariant::Pill {
            return true;
        }
        step(if direction == Direction::Left { -1 } else { 1 });
        false
    });
    let control = use_focusable_control(FocusableControlOptions {
        focus_key,
        disabled: Some(disabled),
        on_press: Some(on_press),
        on_arrow_press: Some(on_arrow_press),
        ..Default::default()
    });
    let node = control.node;
    own_node.set(Some(node));

    // A pill's popup can be opened from elsewhere (lib/popup_openers.rs: LT in the Library) without focusing the
    // pill first, so closing it gives focus back to where it was.
    use_effect_with(
        (variant, disabled, control.focus_key.clone()),
        move |(variant, disabled, own_focus_key)| {
            if *variant != SelectFieldVariant::Pill || *disabled {
                return no_cleanup();
            }
            let off = register_popup_opener(
                own_focus_key,
                Rc::new(move || {
                    let mut menu_anchor = menu_anchor;
                    menu_anchor.set(Some(node));
                }),
            );
            cleanup(move || off())
        },
    );

    let current = options.iter().find(|o| o.value == value);
    let value_text = current.map_or_else(|| value.to_string(), |o| o.label.clone());
    let value_art = current.and_then(|o| o.art.clone());
    let shown_value = rsx! {
        span { class: "select__value", aria_live: "polite",
            if let Some(value_icon) = value_icon {
                span { class: "select__value-icon", {value_icon} }
            }
            if let Some(art) = value_art {
                span { class: "select__value-art", role: "img", aria_label: "{value_text}", {art} }
            } else {
                "{value_text}"
            }
        }
    };

    if variant == SelectFieldVariant::Pill {
        let class = cx!(
            "select",
            "select--pill",
            disabled.then_some("control--disabled"),
            class
        );
        let menu_focus_key = format!("{}:menu", control.focus_key);
        // The popup is a sibling of the pill, not a child: events from the portal would otherwise
        // bubble into the pill's hover/click handlers and re-focus or re-open it.
        return rsx! {
            div {
                "data-ref": "{node}",
                class: "{class}",
                role: "group",
                aria_label: "{label}",
                "aria-disabled": disabled.then_some("true"),
                "aria-expanded": if menu_open { "true" } else { "false" },
                title: "{label}",
                ..control.props,
                if let Some(icon) = icon {
                    span { class: "control__icon", {icon} }
                }
                {shown_value}
                if let Some(direction) = direction {
                    span {
                        class: "select__direction",
                        aria_label: (direction == SelectFieldDirection::Up)
                            .then(|| t.t("components.selectField.reversed")),
                        DirectionArrow { direction }
                    }
                }
                span { class: "select__chevron", aria_hidden: "true", ChevronDown {} }
            }
            if let Some(anchor) = menu_anchor() {
                SelectMenu {
                    anchor,
                    focus_key: menu_focus_key,
                    label: label.clone(),
                    value: value.clone(),
                    options,
                    direction,
                    on_select: move |next: T| {
                        menu_anchor.set(None);
                        if next != value || direction.is_some() {
                            on_change.call(next);
                        }
                    },
                    on_close: move |_: ()| menu_anchor.set(None),
                }
            }
        };
    }

    let class = cx!(
        "control",
        "select",
        disabled.then_some("control--disabled"),
        class
    );
    let description = description.filter(|description| !description.is_empty());
    rsx! {
        div {
            "data-ref": "{node}",
            class: "{class}",
            role: "group",
            aria_label: "{label}",
            "aria-disabled": disabled.then_some("true"),
            ..control.props,
            if let Some(icon) = icon {
                span { class: "control__icon", {icon} }
            }
            div { class: "control__text",
                span { class: "control__label", "{label}" }
                if let Some(description) = description {
                    span { class: "control__desc", "{description}" }
                }
            }
            div { class: "control__body",
                button {
                    r#type: "button",
                    class: "select__arrow",
                    aria_label: t.t("components.selectField.previousOption"),
                    "tabindex": "-1",
                    onclick: move |event: MouseEvent| {
                        event.stop_propagation();
                        if !disabled {
                            step(-1);
                        }
                    },
                    ChevronLeft {}
                }
                {shown_value}
                button {
                    r#type: "button",
                    class: "select__arrow",
                    aria_label: t.t("components.selectField.nextOption"),
                    "tabindex": "-1",
                    onclick: move |event: MouseEvent| {
                        event.stop_propagation();
                        if !disabled {
                            step(1);
                        }
                    },
                    ChevronRight {}
                }
            }
        }
    }
}

/// The direction arrow of a sort-like pill: down for the order's own direction, up for reversed.
#[component]
fn DirectionArrow(direction: SelectFieldDirection) -> Element {
    match direction {
        SelectFieldDirection::Up => rsx! {
            ArrowUp { class: "select-menu__direction", aria_hidden: "true" }
        },
        SelectFieldDirection::Down => rsx! {
            ArrowDown { class: "select-menu__direction", aria_hidden: "true" }
        },
    }
}

#[derive(Props, Clone, PartialEq)]
struct SelectMenuProps<T: SelectValue> {
    anchor: NodeRef,
    focus_key: String,
    label: String,
    value: T,
    options: Vec<SelectOption<T>>,
    #[props(default)]
    direction: Option<SelectFieldDirection>,
    on_select: EventHandler<T>,
    on_close: EventHandler<()>,
}

/// The pill's popup: every option as a MenuItem (the current one ticked), below the pill and at least as
/// wide, or above it when there is more room there. Portaled to the page's end with its own focus and action
/// layer, so B / Escape / a click outside close it and focus returns to the pill.
#[component]
fn SelectMenu<T: SelectValue>(props: SelectMenuProps<T>) -> Element {
    let SelectMenuProps {
        anchor,
        focus_key,
        label,
        value,
        options,
        direction,
        on_select,
        on_close,
    } = props;
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: Some(format!("{focus_key}:{value}")),
        ..Default::default()
    });
    let latest_close = use_latest(on_close);
    let close = move || {
        let on_close = latest_close.cloned();
        on_close.call(());
    };
    use_action_handlers_on_layer(
        &layer.layer_id,
        [(ButtonAction::Back, action_handler(close))]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));

    // PORT-NOTE: the original measured the anchor while rendering. The page answers a moment later here, so the list is
    // laid out but transparent until its place is known.
    let mut position = use_signal(|| None::<SelectMenuPlacement>);
    use_effect_with((anchor, options.len()), move |&(anchor, count)| {
        let measuring = Rc::new(std::cell::RefCell::new(None::<dioxus::core::Task>));
        let update = {
            let measuring = measuring.clone();
            move || {
                let task = rt::spawn_detached(async move {
                    if let Some(placed) = place_select_menu(anchor, count).await {
                        position.set(Some(placed));
                    }
                });
                if let Some(previous) = measuring.borrow_mut().replace(task) {
                    previous.cancel();
                }
            }
        };
        update();
        let off = dom::listen(
            NodeRef::window(),
            "resize",
            ListenOptions::FRAME,
            move |_event| update(),
        );
        cleanup(move || {
            off();
            if let Some(task) = measuring.borrow_mut().take() {
                task.cancel();
            }
        })
    });

    // A click on the backdrop itself (`event.target === event.currentTarget`) closes the list.
    let backdrop = use_node_ref();
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            close()
        })
    });

    let position = position();
    let class = cx!(
        "select-menu",
        position
            .is_some_and(|position| position.above)
            .then_some("select-menu--above")
    );
    let style = position.map_or_else(
        || "opacity: 0;".to_string(),
        |position| position.style.css(),
    );
    rsx! {
        Portal {
            div {
                "data-ref": "{backdrop}",
                class: "select-menu-backdrop",
                onclick: move |event: MouseEvent| event.stop_propagation(),
                FocusContext { value: focus_key.clone(),
                    div {
                        "data-ref": "{layer.node}",
                        class: "{class}",
                        style: "{style}",
                        role: "listbox",
                        aria_label: "{label}",
                        "data-focus-key": "{focus_key}",
                        Menu {
                            for option in options {
                                MenuItem {
                                    key: "{option.value}",
                                    focus_key: format!("{focus_key}:{}", option.value),
                                    label: option.label.clone(),
                                    icon: option.icon.clone(),
                                    selected: option.value == value,
                                    trailing: (option.value == value).then(|| match direction {
                                        Some(direction) => rsx! {
                                            DirectionArrow { direction }
                                        },
                                        None => rsx! {
                                            Check { class: "select-menu__check" }
                                        },
                                    }),
                                    on_press: {
                                        let picked = option.value.clone();
                                        move |_: ()| on_select.call(picked.clone())
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// PORT-NOTE: SelectField.tsx has no test file; this checks its stepping rule.
#[cfg(test)]
mod tests {
    use super::next_index;

    #[test]
    fn stepping_wraps_only_when_asked() {
        assert_eq!(next_index(0, 3, 1, true), Some(1));
        assert_eq!(next_index(2, 3, 1, true), Some(0));
        assert_eq!(next_index(0, 3, -1, true), Some(2));
        assert_eq!(next_index(2, 3, 1, false), None);
        assert_eq!(next_index(0, 3, -1, false), None);
        assert_eq!(next_index(0, 1, 1, true), None);
        assert_eq!(next_index(0, 0, 1, true), None);
    }
}
