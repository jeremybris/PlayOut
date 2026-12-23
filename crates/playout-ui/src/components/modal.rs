use std::rc::Rc;
use std::sync::LazyLock;

use dioxus::prelude::*;
use regex::Regex;

use crate::cx;
use crate::dom::{self, use_node_ref, ListenOptions};
use crate::hooks::modal_closing::use_modal_closing;
use crate::hooks::use_action_handlers::{use_action_handlers_on_layer, LayerContext};
use crate::hooks::use_focus_layer::{use_focus_layer, FocusLayerOptions};
use crate::i18n::use_t;
use crate::icons::X;
use crate::input::actions::{ActionHandler, ActionHandlers, ActionSource, ButtonAction};
use crate::input::focus::FocusContext;
use crate::react::{cleanup, no_cleanup, use_effect_with, use_latest, use_mount};
use crate::rt;

use super::icon_button::{IconButton, IconButtonVariant};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ModalSize {
    Panel,
    Sheet,
    #[default]
    Dialog,
}

impl ModalSize {
    pub const fn as_str(self) -> &'static str {
        match self {
            ModalSize::Panel => "panel",
            ModalSize::Sheet => "sheet",
            ModalSize::Dialog => "dialog",
        }
    }
}

#[derive(Props, Clone, PartialEq)]
pub struct ModalProps {
    /// panel = the big detail panel (1680x960u, 24u corners, no scrim);
    /// dialog = centred popup (880x640u max; `narrow` = 640u wide) over a scrim;
    /// sheet = right-side glass sheet (560u wide, full height).
    #[props(default)]
    pub size: ModalSize,
    /// Dialog only: 640u wide instead of 880u (confirmations, launch errors).
    #[props(default)]
    pub narrow: bool,
    /// Focus key of the modal container; focus keys of children are conventionally prefixed with it ('settings:...').
    pub focus_key: String,
    /// Child to focus first instead of the top-left one.
    #[props(default)]
    pub preferred_child_focus_key: Option<String>,
    /// Called on B / Escape / backdrop click / the close button.
    pub on_close: EventHandler<()>,
    /// Header title (omitted = no header; the body then fills the modal).
    #[props(default)]
    pub title: Option<String>,
    #[props(default)]
    pub subtitle: Option<String>,
    /// Extra header content right of the title (e.g. a store pill), before the close button.
    #[props(default)]
    pub header_actions: Option<Element>,
    /// Hide the X button (dialogs with explicit buttons).
    #[props(default)]
    pub hide_close: bool,
    /// Footer content (usually buttons, right-aligned).
    #[props(default)]
    pub footer: Option<Element>,
    /// Render children directly inside the modal frame without header/body/footer wrappers: the detail panel
    /// draws its own art, gradients and action bar. `title`, `footer` and `hide_close` are ignored when bare.
    #[props(default)]
    pub bare: bool,
    /// Dim the page behind the modal (default: true for dialog and sheet, false for panel).
    #[props(default)]
    pub scrim: Option<bool>,
    /// Close when the backdrop is clicked/tapped (default true).
    #[props(default = true)]
    pub close_on_backdrop: bool,
    #[props(default)]
    pub aria_label: Option<String>,
    #[props(default)]
    pub class: Option<String>,
    #[props(default)]
    pub body_class: Option<String>,
    pub children: Element,
}

/// One handler of a layer: it takes the button (`() => { ... }` returned undefined, which counts as handled).
pub(super) fn action_handler(run: impl Fn() + 'static) -> ActionHandler {
    Rc::new(move |_action: ButtonAction, _source: ActionSource| {
        run();
        true
    })
}

/// `parseFloat(getComputedStyle(el).animationDuration)`: the number a CSS time starts with ("0.18s, 0s" is 0.18).
pub(super) fn leading_number(value: &str) -> Option<f64> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?").expect("static regex")
    });
    NUMBER.find(value.trim_start())?.as_str().parse().ok()
}

/// Backdrop + panel. Isolates focus to its children (a focus boundary through use_focus_layer), pushes
/// an action layer so only this modal receives back/x/y/... while it is on top, focuses its first (or
/// preferred) focusable on mount and restores the previous focus on unmount. B / Escape call on_close.
///
/// Inside, register per-modal buttons with use_action_handlers(); they land on this modal's layer.
/// Focus keys for children: `{focus_key}:...` (not enforced, just the convention screens follow).
///
/// Closing: App's ModalHost keeps a closed modal mounted and marks it closing (ModalClosingContext); the
/// modal releases its focus/action layer at once (focus returns to the opener, the layer below gets the
/// buttons again; directions and A are frozen by the host until the exit ends), plays its exit animation
/// (backdrop fade, panel scale-down) with pointer events off and reports animationend, after which the
/// host unmounts it.
#[component]
pub fn Modal(props: ModalProps) -> Element {
    let ModalProps {
        size,
        narrow,
        focus_key,
        preferred_child_focus_key,
        on_close,
        title,
        subtitle,
        header_actions,
        hide_close,
        footer,
        bare,
        scrim,
        close_on_backdrop,
        aria_label,
        class,
        body_class,
        children,
    } = props;
    let t = use_t();
    let modal_closing = use_modal_closing();
    let closing = modal_closing.closing;
    // Closing releases the focus/action layer at once (the layer below is interactive and focus returns to
    // the opener while the exit animation plays); ModalHost unmounts the DOM when the animation ends.
    let layer = use_focus_layer(FocusLayerOptions {
        focus_key: focus_key.clone(),
        preferred_child_focus_key,
        closing: Some(closing),
        ..Default::default()
    });
    let node = layer.node;
    // The handlers of the newest render: a Dioxus handler of an older one may be gone.
    let latest_close = use_latest(on_close);
    use_action_handlers_on_layer(
        &layer.layer_id,
        [(
            ButtonAction::Back,
            action_handler(move || {
                let on_close = latest_close.cloned();
                on_close.call(());
            }),
        )]
        .into_iter()
        .collect::<ActionHandlers>(),
        Some(!closing),
    );
    // <LayerContext.Provider value={layerId}>: this component is the provider, everything it renders is inside.
    use_context_provider(|| Signal::new(LayerContext(layer.layer_id.clone())));

    // PORT-NOTE: `event.target === event.currentTarget` does not exist in a Dioxus handler: the backdrop click and the
    // panel's animationend are listeners that only report events of the element itself.
    let backdrop = use_node_ref();
    use_effect_with(!closing && close_on_backdrop, move |closes| {
        if !*closes {
            return no_cleanup();
        }
        let off = dom::listen(backdrop, "click", ListenOptions::SELF_ONLY, move |_event| {
            let on_close = latest_close.cloned();
            on_close.call(());
        });
        cleanup(move || off())
    });

    // The exit animation ended (or never ran: animations off, reduced motion): let the host unmount us.
    let latest_closing = use_latest(modal_closing);
    use_mount(move || {
        dom::listen(
            node,
            "animationend",
            ListenOptions::SELF_ONLY,
            move |_event| {
                let current = latest_closing.cloned();
                if current.closing {
                    current.on_closed.call(());
                }
            },
        )
    });
    use_effect_with(closing, move |closing| {
        if !*closing {
            return no_cleanup();
        }
        let task = rt::spawn_detached(async move {
            let duration = node
                .computed_style("animation-duration")
                .await
                .and_then(|value| leading_number(&value))
                .unwrap_or(0.0);
            if duration <= 0.0 {
                let current = latest_closing.cloned();
                current.on_closed.call(());
            }
        });
        cleanup(move || task.cancel())
    });

    let dim = scrim.unwrap_or(size != ModalSize::Panel);
    let show_header = !bare && (title.is_some() || header_actions.is_some() || !hide_close);
    let backdrop_class = cx!(
        "modal-backdrop",
        dim.then_some("modal-backdrop--scrim"),
        (size == ModalSize::Sheet).then_some("modal-backdrop--sheet"),
        closing.then_some("modal-backdrop--closing")
    );
    let modal_class = cx!(
        "modal",
        format!("modal--{}", size.as_str()),
        narrow.then_some("modal--narrow"),
        closing.then_some("modal--closing"),
        class
    );
    let body_class = cx!("modal__body", body_class);
    let aria_label = aria_label.or_else(|| title.clone());
    let subtitle = subtitle.filter(|subtitle| !subtitle.is_empty());
    rsx! {
        div { "data-ref": "{backdrop}", class: "{backdrop_class}",
            FocusContext { value: focus_key.clone(),
                div {
                    "data-ref": "{node}",
                    class: "{modal_class}",
                    role: "dialog",
                    "aria-modal": "true",
                    aria_label,
                    "data-focus-key": "{focus_key}",
                    if bare {
                        {children}
                    } else {
                        if show_header {
                            div { class: "modal__header",
                                div { class: "u-grow",
                                    if let Some(title) = title {
                                        div { class: "modal__title", "{title}" }
                                    }
                                    if let Some(subtitle) = subtitle {
                                        div { class: "modal__subtitle", "{subtitle}" }
                                    }
                                }
                                {header_actions}
                                if !hide_close {
                                    IconButton {
                                        icon: rsx! { X {} },
                                        aria_label: t.t("components.modal.close"),
                                        variant: IconButtonVariant::Glass,
                                        focus_key: "{focus_key}:close",
                                        on_press: on_close,
                                    }
                                }
                            }
                        }
                        div { class: "{body_class}", {children} }
                        if let Some(footer) = footer {
                            div { class: "modal__footer", {footer} }
                        }
                    }
                }
            }
        }
    }
}

// PORT-NOTE: Modal.tsx has no test file; this checks its one pure helper.
#[cfg(test)]
mod tests {
    use super::leading_number;

    #[test]
    fn reads_the_number_a_css_time_starts_with() {
        assert_eq!(leading_number("0.18s"), Some(0.18));
        assert_eq!(leading_number("0.18s, 0s"), Some(0.18));
        assert_eq!(leading_number("0s"), Some(0.0));
        assert_eq!(leading_number(""), None);
        assert_eq!(leading_number("auto"), None);
    }
}
