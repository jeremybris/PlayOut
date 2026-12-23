//! Whether the start-up spinner can make way for the Library: the port of hooks/useLibraryShown.ts.

use dioxus::prelude::*;

use crate::react::*;
use crate::rt;
use crate::state::library::use_library_store;
use crate::state::settings::use_settings_store;
use crate::state::ui::use_ui_store;

/// How long the start-up spinner may show before the Library shows anyway (a load that never ends).
pub const STARTUP_TIMEOUT_MS: u64 = 10_000;

/// The Library can show: its tabs are restored on the last session's tab (ui.library_ready). A library that failed to
/// load with no saved tabs never restores them (there are no games to make the first run's tabs from): the Library
/// shows anyway once both loads ended, as before, rather than a loading screen that never ends. A load that never ends
/// (a hung settings or library call) shows it after STARTUP_TIMEOUT_MS, so the Power button and the tabs are reachable;
/// the saved tab is then restored whenever the load does end.
pub fn use_library_shown() -> bool {
    let ready = use_ui_store(|s| s.library_ready);
    let stuck =
        use_library_store(|s| s.loaded && s.error.as_deref().is_some_and(|err| !err.is_empty()));
    let settings_loaded = use_settings_store(|s| s.loaded);
    let mut timed_out = use_signal(|| false);
    let shown = ready || (stuck && settings_loaded);
    use_effect_with(shown, move |shown| {
        if *shown {
            return no_cleanup();
        }
        let timer = rt::set_timeout(STARTUP_TIMEOUT_MS, move || {
            tracing::warn!(
                "[playout:app] the library or the settings took too long to load: showing the Library anyway"
            );
            set_if_changed(&mut timed_out, true);
        });
        cleanup(move || rt::clear_timeout(timer))
    });
    // Read on every render (never behind the `||`), so the component always follows it.
    let timed_out = timed_out();
    shown || timed_out
}
