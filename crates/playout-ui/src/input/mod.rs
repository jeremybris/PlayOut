// <generated-mods> (keep this block; module list is generated)
pub mod actions;
pub mod focus;
pub mod gamepad;
pub mod keyboard;
pub mod overlay_pause;
pub mod pointer;
pub mod stick_scroll;
pub mod stick_scroll_x;
#[cfg(test)]
mod actions_tests;
#[cfg(test)]
mod gamepad_tests;
#[cfg(test)]
mod keyboard_tests;
#[cfg(test)]
mod pointer_tests;
#[cfg(test)]
mod stick_scroll_tests;
#[cfg(test)]
mod stick_scroll_x_tests;
// </generated-mods>

use crate::react::Unsubscribe;

pub use actions::*;
pub use focus::*;
pub use gamepad::{
    active_gamepad, is_gamepad_paused, rumble, set_gamepad_active_elsewhere,
    set_gamepad_needs_focus, set_gamepad_paused, start_gamepad_polling, STANDARD_BUTTONS,
};
pub use keyboard::{action_for_key, is_editable, start_keyboard};
pub use pointer::start_pointer;

/// Initialise every input source once: the focus engine, keyboard, pointer and gamepad polling.
/// Returns a function that stops them all (App calls it on unmount).
pub fn init_input() -> Unsubscribe {
    init_focus();
    let stops = [start_keyboard(), start_pointer(), start_gamepad_polling()];
    Box::new(move || {
        for stop in stops {
            stop();
        }
    })
}
