//! Keeps the UI's language on settings.system.language, in PlayOut's window and the overlay's alike (both get
//! 'settings:changed'). Kept apart from `i18n` itself so the settings store may use t() without an import cycle.
//!
//! [`init`] is what importing followSettings.ts did; `entry` calls it once per window.

use std::cell::Cell;

use super::set_language;
use crate::state::settings::{SettingsState, SETTINGS_STORE};
use crate::window_local::WindowLocal;

/// `state.settings?.system.language`.
fn language_of(state: &SettingsState) -> Option<&str> {
    state.settings.as_ref().map(|s| s.system.language.as_str())
}

/// What importing this module did in the renderer. Called once per window by `entry`.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }

    set_language(language_of(&SETTINGS_STORE.get_state()).unwrap_or(""));
    // Never stopped: it lives as long as the window.
    let _ = SETTINGS_STORE.subscribe(|state, previous| {
        let next = language_of(state);
        if next != language_of(previous) {
            set_language(next.unwrap_or(""));
        }
    });
}
