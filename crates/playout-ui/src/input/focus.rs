//! The single focus engine: the port of `@noriginmedia/norigin-spatial-navigation` ([`crate::spatial`]), initialised
//! once here. Screens import everything focus-related from this module (or from `input`) and never from `spatial`
//! directly.
//!
//! The engine's own window key listeners are neutralised (see [`init_focus`]): every key and gamepad button goes
//! through `input/keyboard.rs` / `input/gamepad.rs` -> `dispatch_action`, which calls [`press_arrow`] /
//! [`navigate_by_direction`] / [`press_enter`] below. That keeps text fields, modifier keys and the modal layer stack
//! in one place.

use std::cell::Cell;

use crate::spatial::{init, set_key_map, InitConfig, KeyMap, SpatialNavigation};
use crate::window_local::WindowLocal;

pub use crate::spatial::{
    clear_last_focused_child, does_focusable_exist, get_current_focus_key, navigate_by_direction,
    pause, resume, set_focus, set_focus_with, update_all_layouts, use_focus_context, use_focusable,
    ArrowPressHandler, ArrowReleaseHandler, Direction, EnterPressHandler, EnterReleaseHandler,
    FocusContext, FocusDetails, FocusHandler, FocusableComponentLayout, KeyPressDetails,
    UseFocusableConfig, UseFocusableResult, ROOT_FOCUS_KEY,
};

/// A key code that no keyboard event ever produces; used to unbind the engine's built-in key map.
const UNBOUND: &str = "PlayOut:unbound";

static INITIALISED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Initialise the focus engine (idempotent). Called by `init_input()`; safe to call again.
pub fn init_focus() {
    if INITIALISED.replace(true) {
        return;
    }
    init(InitConfig {
        should_focus_dom_node: false,
        should_use_native_events: true,
        throttle: 0,
        throttle_keypresses: false,
        debug: false,
        visual_debug: false,
        ..InitConfig::default()
    });
    let unbound = || vec![UNBOUND.to_string()];
    set_key_map(KeyMap {
        left: unbound(),
        right: unbound(),
        up: unbound(),
        down: unbound(),
        enter: unbound(),
    });
}

/// Whether `focus_key` names a focusable that is there and takes the focus (a disabled control does not).
pub fn is_participating_focusable(focus_key: &str) -> bool {
    SpatialNavigation::service().is_participating_focusable_component(focus_key)
}

/// Activate the focused element (its `on_enter_press`). What Norigin does for its Enter key.
pub fn press_enter() {
    SpatialNavigation::on_enter_press(KeyPressDetails::default());
}

/// Release after [`press_enter`] (`on_enter_release` of the focused element).
pub fn release_enter() {
    SpatialNavigation::on_enter_release();
}

/// Give the focused element first refusal of a direction (its `on_arrow_press`; Slider and SelectField return
/// false to consume left/right). Returns true when the element consumed the press and navigation must not run.
pub fn press_arrow(direction: Direction) -> bool {
    !SpatialNavigation::on_arrow_press(direction, KeyPressDetails::default())
}

/// Counterpart of [`press_arrow`] for elements that care about releases.
pub fn release_arrow(direction: Direction) {
    SpatialNavigation::on_arrow_release(direction);
}

/// The focus key of the focused element, or `None` when nothing is focused.
pub fn focused_key() -> Option<String> {
    get_current_focus_key().filter(|key| !key.is_empty())
}

/// True while the focused element is inside the container with the given focus key.
pub fn is_focus_within(container_focus_key: &str) -> bool {
    let Some(key) = focused_key() else {
        return false;
    };
    key == container_focus_key || SpatialNavigation::is_descendant_of(&key, container_focus_key)
}
