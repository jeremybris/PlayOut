//! The shared behaviour of every focusable control (Button, IconButton, GameCard, Slider, keys, ...): the port of
//! hooks/useFocusableControl.ts.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::dom::{self, ListenOptions, NodeRef};
use crate::hooks::use_scroll_into_view::{use_scroll_into_view, ScrollIntoViewOptions};
use crate::input::focus::{
    use_focusable, ArrowPressHandler, EnterPressHandler, FocusDetails, FocusHandler,
    UseFocusableConfig,
};
use crate::input::pointer::{is_stationary_move, is_synthetic_mouse_enter};
use crate::react::*;
use crate::rt::{self, Timer};
use crate::state::ui::{InputMethod, UI_STORE};

/// `scroll?: boolean | ScrollIntoViewOptions`: `Some(false.into())`, `Some(options.into())`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FocusableControlScroll {
    /// Whether to scroll into view on focus, with the default options.
    Enabled(bool),
    Options(ScrollIntoViewOptions),
}

impl From<bool> for FocusableControlScroll {
    fn from(enabled: bool) -> Self {
        Self::Enabled(enabled)
    }
}

impl From<ScrollIntoViewOptions> for FocusableControlScroll {
    fn from(options: ScrollIntoViewOptions) -> Self {
        Self::Options(options)
    }
}

#[derive(Clone, Default)]
pub struct FocusableControlOptions {
    pub focus_key: Option<String>,
    /// Activation: A / Enter / click / tap.
    pub on_press: Option<EventHandler<()>>,
    /// Called when the control receives focus (any source).
    pub on_focus: Option<FocusHandler>,
    pub on_blur: Option<FocusHandler>,
    /// Return false to consume a direction (e.g. a slider adjusting on left/right).
    pub on_arrow_press: Option<ArrowPressHandler>,
    pub disabled: Option<bool>,
    /// Set false to keep the element out of navigation while still rendering it.
    pub focusable: Option<bool>,
    /// Mouse hover dwell before the control takes focus (cards use 60 ms).
    pub hover_delay_ms: Option<u64>,
    /// Scroll into view on focus: true (default), false, or options.
    pub scroll: Option<FocusableControlScroll>,
    /// Container options passed through to the focus engine.
    pub track_children: Option<bool>,
    pub save_last_focused_child: Option<bool>,
    pub preferred_child_focus_key: Option<String>,
    pub is_focus_boundary: Option<bool>,
    pub auto_restore_focus: Option<bool>,
    pub force_focus: Option<bool>,
}

impl FocusableControlOptions {
    fn is_disabled(&self) -> bool {
        self.disabled.unwrap_or(false)
    }

    fn is_focusable(&self) -> bool {
        self.focusable.unwrap_or(true)
    }
}

#[derive(Clone, PartialEq)]
pub struct FocusableControl {
    /// The original's `ref`: put `"data-ref": "{node}"` on the control's element.
    pub node: NodeRef,
    pub focused: bool,
    pub has_focused_child: bool,
    pub focus_key: String,
    pub focus_self: Callback<FocusDetails>,
    /// Spread on the control's element: the hover and click listeners, `data-focused` ("true" while focused) and
    /// `tabindex` -1. Always the same attributes in the same order (Dioxus compares spreads by position and name).
    pub props: Vec<Attribute>,
}

/// Focus engine focusable + hover-to-focus + click/tap-to-activate + scroll into view. Spread `props` on the
/// element and attach `node`; `focused` drives the visual state (also exposed as data-focused for CSS).
///
/// PORT-NOTE: `props` has no `onpointermove`. The original only looked at the first pointermove with real motion after
/// a synthetic enter; Dioxus events carry no `movementX/Y` and a handler costs a round trip per event, so that move is
/// awaited with a `dom::listen` that exists only while the control is armed.
pub fn use_focusable_control(options: FocusableControlOptions) -> FocusableControl {
    let latest = use_latest(options.clone());

    // Handlers with one identity for the life of the component, so the engine is not updated on every render. Each
    // copies the caller's handler out before calling it: it may re-render this component.
    let (on_enter_press, on_focus, on_blur, on_arrow_press) = use_hook(|| {
        let on_enter_press: EnterPressHandler = Rc::new(move |_details| {
            let current = latest.cloned();
            if current.is_disabled() {
                return;
            }
            if let Some(on_press) = current.on_press {
                on_press.call(());
            }
        });
        let on_focus: FocusHandler = Rc::new(move |layout, details| {
            let handler = latest.read().on_focus.clone();
            if let Some(handler) = handler {
                handler(layout, details);
            }
        });
        let on_blur: FocusHandler = Rc::new(move |layout, details| {
            let handler = latest.read().on_blur.clone();
            if let Some(handler) = handler {
                handler(layout, details);
            }
        });
        let on_arrow_press: ArrowPressHandler = Rc::new(move |direction, details| {
            let handler = latest.read().on_arrow_press.clone();
            handler.is_none_or(|handler| handler(direction, details))
        });
        (on_enter_press, on_focus, on_blur, on_arrow_press)
    });

    let focusable = use_focusable(UseFocusableConfig {
        focusable: Some(options.is_focusable() && !options.is_disabled()),
        focus_key: options.focus_key,
        on_enter_press: Some(on_enter_press),
        on_focus: Some(on_focus),
        on_blur: Some(on_blur),
        on_arrow_press: Some(on_arrow_press),
        track_children: options.track_children,
        save_last_focused_child: options.save_last_focused_child,
        preferred_child_focus_key: options.preferred_child_focus_key,
        is_focus_boundary: options.is_focus_boundary,
        auto_restore_focus: options.auto_restore_focus,
        force_focus: options.force_focus,
        ..Default::default()
    });
    let node = focusable.node;
    let focused = focusable.focused;
    let focus_self = focusable.focus_self;

    let (scrolls, scroll_options) = match options.scroll {
        None => (true, None),
        Some(FocusableControlScroll::Enabled(enabled)) => (enabled, None),
        Some(FocusableControlScroll::Options(options)) => (true, Some(options)),
    };
    use_scroll_into_view(node, focused && scrolls, scroll_options);

    let mut hover_timer = use_ref(|| None::<Timer>);
    let mut clear_hover = move || {
        let timer = hover_timer.take();
        rt::clear_timeout(timer);
    };

    // A synthetic enter (see on_pointer_enter) arms the control: the first pointermove with real motion over
    // it is then the hover the enter was not. Armed: the listener waiting for that move.
    let mut armed = use_ref(|| None::<Unsubscribe>);
    let mut disarm = move || {
        let stop = armed.take();
        if let Some(stop) = stop {
            stop();
        }
    };

    use_unmount(move || {
        disarm();
        clear_hover();
    });

    let mut begin_hover = move || {
        clear_hover();
        // Hover is mouse input even before the pointermove reaches the window listener (pointer.rs).
        UI_STORE.set_input_method(InputMethod::Mouse);
        let delay = latest.read().hover_delay_ms.unwrap_or(0);
        if delay > 0 {
            hover_timer.set(Some(rt::set_timeout(delay, move || {
                hover_timer.set(None);
                focus_self.call(FocusDetails::source("mouse"));
            })));
        } else {
            focus_self.call(FocusDetails::source("mouse"));
        }
    };

    let hoverable = move |pointer_type: &str| {
        let current = latest.read();
        pointer_type == "mouse" && !current.is_disabled() && current.is_focusable()
    };

    let on_pointer_enter = use_callback(move |event: PointerEvent| {
        if !hoverable(&event.pointer_type()) {
            return;
        }
        disarm();
        // A card that slides under a stationary cursor (scrollIntoView, the row stack's translateY while the
        // gamepad navigates, the window appearing under the cursor) fires pointerenter without any mouse
        // motion: neither a hover nor mouse input until the cursor really moves over the control.
        if is_synthetic_mouse_enter(event.client_coordinates()) {
            let stop = dom::listen(node, "pointermove", ListenOptions::DEFAULT, move |event| {
                if !hoverable(&event.pointer_type) || is_stationary_move(event) {
                    return;
                }
                disarm();
                begin_hover();
            });
            armed.set(Some(stop));
            return;
        }
        begin_hover();
    });

    let on_pointer_leave = use_callback(move |_: PointerEvent| {
        disarm();
        clear_hover();
    });

    let on_click = use_callback(move |event: MouseEvent| {
        clear_hover();
        let current = latest.cloned();
        if current.is_disabled() {
            return;
        }
        event.stop_propagation();
        let method = UI_STORE.with(|s| s.input_method);
        focus_self.call(FocusDetails::source(method.as_str()));
        if let Some(on_press) = current.on_press {
            on_press.call(());
        }
    });

    FocusableControl {
        node,
        focused,
        has_focused_child: focusable.has_focused_child,
        focus_key: focusable.focus_key,
        focus_self,
        props: vec![
            onpointerenter(move |event: PointerEvent| on_pointer_enter.call(event)),
            onpointerleave(move |event: PointerEvent| on_pointer_leave.call(event)),
            onclick(move |event: MouseEvent| on_click.call(event)),
            Attribute::new("data-focused", focused.then_some("true"), None, false),
            Attribute::new("tabindex", "-1", None, false),
        ],
    }
}
