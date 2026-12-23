//! The in-game overlay's page (docs/home-overlay.md, "In-game overlay"): `?overlay=1&ingame=1`. PlayOut renders it
//! offscreen and the game draws it inside its own frames, alpha-blended over them, so the page differs from the
//! window overlay's in a few ways:
//!
//! - it is never focused and the page gets no pads: it reads the pads PlayOut sends ('overlay:pad');
//! - no local music player (the window overlay's page stays the one player; this page shows Windows' media only);
//! - no backdrop blur (there is nothing behind an offscreen page to blur): the panels are near-opaque instead;
//! - anything that needs a desktop window (a folder picker, an elevation prompt) closes the overlay first.

use std::cell::Cell;

use crate::page;
use crate::window_local::WindowLocal;

/// Whether a page's query string asks for the in-game overlay (both `overlay=1` and `ingame=1`).
pub fn is_ingame_query(search: &str) -> bool {
    let params = page::parse_search(search);
    // `URLSearchParams.get`: the first value of a name.
    let is_one = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .is_some_and(|(_, value)| value == "1")
    };
    is_one("overlay") && is_one("ingame")
}

static CACHED: WindowLocal<Cell<Option<bool>>> = WindowLocal::new(|| Cell::new(None));

/// Whether this page is the in-game overlay (read once from the page's URL).
pub fn is_ingame_overlay() -> bool {
    if let Some(cached) = CACHED.get() {
        return cached;
    }
    let ingame = is_ingame_query(&page::search());
    CACHED.set(Some(ingame));
    ingame
}
