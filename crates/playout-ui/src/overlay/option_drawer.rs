//! A drawer of choices beside the overlay's panel: the port of overlay/OptionDrawer.tsx.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::components::menu_item::{Menu, MenuItem};
use crate::dom::{self, use_node_ref, ListenOptions};
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::icons::Check;
use crate::input::actions::{ActionHandler, ActionHandlers, ActionSource, ButtonAction};
use crate::input::focus::FocusContext;
use crate::react::use_mount;

#[derive(Debug, Clone, PartialEq)]
pub struct DrawerOption {
    pub key: String,
    pub label: String,
    /// A second, smaller line under the label (what a performance overlay level shows).
    pub detail: Option<String>,
    pub selected: bool,
}

#[derive(Props, Clone, PartialEq)]
pub struct OptionDrawerProps {
    #[props(into)]
    pub focus_key: String,
    #[props(into)]
    pub title: String,
    pub options: Vec<DrawerOption>,
    pub on_select: EventHandler<String>,
    pub on_close: EventHandler<()>,
}

/// A drawer of choices that slides out beside the panel (refresh rate, resolution, frame rate limit, performance
/// overlay). It is its own focus and action layer: B / Escape / a click beside it close it and focus returns to the
/// tile that opened it.
#[component]
pub fn OptionDrawer(props: OptionDrawerProps) -> Element {
    let OptionDrawerProps {
        focus_key,
        title,
        options,
        on_select,
        on_close,
    } = props;
    let selected = options.iter().find(|o| o.selected);
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key: selected.map(|selected| format!("{focus_key}:{}", selected.key)),
        ..Default::default()
    });
    let back: ActionHandler = Rc::new(move |_action: ButtonAction, _source: ActionSource| {
        on_close.call(());
        true
    });
    use_action_handlers_on_layer(
        &layer.layer_id,
        [(ButtonAction::Back, back)]
            .into_iter()
            .collect::<ActionHandlers>(),
        None,
    );
    // `LayerContext.Provider`: everything this component renders is inside.
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));

    // A click on the backdrop itself (`event.target === event.currentTarget`), not one inside the drawer.
    let backdrop = use_node_ref();
    use_mount(move || {
        dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            on_close.call(());
        })
    });

    let node = layer.node;
    rsx! {
        div { "data-ref": "{backdrop}", class: "ov-drawer-backdrop",
            FocusContext { value: focus_key.clone(),
                div {
                    "data-ref": "{node}",
                    class: "ov-drawer",
                    role: "dialog",
                    aria_label: "{title}",
                    div { class: "ov-drawer__title", "{title}" }
                    div { class: "ov-drawer__list",
                        Menu { aria_label: title.clone(),
                            for option in options {
                                DrawerItem {
                                    key: "{option.key}",
                                    focus_key: format!("{focus_key}:{}", option.key),
                                    option,
                                    on_select,
                                    on_close,
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One choice of the drawer.
// PORT-NOTE: written inline in the original's list; a component of its own here, so each row keeps its handler.
#[component]
fn DrawerItem(
    focus_key: String,
    option: DrawerOption,
    on_select: EventHandler<String>,
    on_close: EventHandler<()>,
) -> Element {
    let DrawerOption {
        key,
        label,
        detail,
        selected,
    } = option;
    let detail = detail.filter(|detail| !detail.is_empty());
    let has_detail = detail.is_some();
    let trailing = (selected || has_detail).then(|| {
        rsx! {
            if selected {
                Check { class: "ov-drawer__check" }
            }
            if let Some(detail) = detail {
                span { class: "ov-drawer__detail", "{detail}" }
            }
        }
    });
    rsx! {
        MenuItem {
            focus_key,
            label,
            selected,
            class: has_detail.then(|| "ov-drawer__item--detail".to_string()),
            trailing,
            on_press: move |_: ()| {
                on_close.call(());
                if !selected {
                    on_select.call(key.clone());
                }
            },
        }
    }
}
