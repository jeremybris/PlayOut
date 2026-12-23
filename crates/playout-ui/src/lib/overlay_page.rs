//! Whether this page is the home overlay's (`?overlay=1`, docs/home-overlay.md): its window or the in-game overlay's
//! offscreen page. Shared code that would otherwise do the main window's work at start (state/library.rs loads the
//! whole library) asks this first: the overlay keeps only the running game (overlay/running_game.rs).

use std::cell::Cell;

use crate::page;
use crate::window_local::WindowLocal;

/// Whether a page's query string asks for the overlay (`overlay=1`, with or without `ingame=1`).
pub fn is_overlay_query(search: &str) -> bool {
    page::parse_search(search)
        .iter()
        .find(|(key, _)| key == "overlay")
        .is_some_and(|(_, value)| value == "1")
}

static CACHED: WindowLocal<Cell<Option<bool>>> = WindowLocal::new(|| Cell::new(None));

/// Whether this page is the overlay (read once from the window's query string; false without a window, e.g. in tests).
pub fn is_overlay_page() -> bool {
    if let Some(cached) = CACHED.get() {
        return cached;
    }
    let overlay = is_overlay_query(&page::search());
    CACHED.set(Some(overlay));
    overlay
}
