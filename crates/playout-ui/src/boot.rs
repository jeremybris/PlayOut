//! What a window needs before its first render.
//!
//! In Electron the preload script put `window.playout` on the page, the URL carried the window's parameters, and the
//! bundle carried the styles and images. Here the binary hands the same things to each window through a
//! [`WindowBoot`]:
//!
//! ```ignore
//! // crates/playout (the binary): PlayOut's own window
//! let boot = WindowBoot::new(api.clone(), "");
//! dioxus::desktop::launch::launch_virtual_dom(
//!     boot::virtual_dom(playout_ui::entry::Root, boot.clone()),
//!     boot::desktop_config(&boot).with_window(main_window_builder()),
//! );
//!
//! // the overlay's window, from inside the app
//! let boot = WindowBoot::new(api.clone(), "?overlay=1");
//! dioxus::desktop::window().new_window(
//!     boot::virtual_dom(playout_ui::entry::Root, boot.clone()),
//!     boot::desktop_config(&boot).with_window(overlay_window_builder()),
//! );
//! ```
//!
//! and the root component (`entry::Root`, the port of main.tsx) starts with [`use_boot`]:
//!
//! ```ignore
//! #[component]
//! pub fn Root() -> Element {
//!     use_boot();                       // first hook: API, page parameters, DOM bridge, images
//!     use_hook(|| { init_focus(); /* ... the rest of main.tsx's module body, once ... */ });
//!     if is_overlay_window() { rsx! { OverlayApp {} } } else { rsx! { App {} } }
//! }
//! ```
//!
//! Each window is its own `VirtualDom` on the main thread, so each has its own stores and window-locals
//! (`window_local`), as each Electron window had its own renderer process.

use std::sync::Arc;

use dioxus::core::{use_hook, Element, VirtualDom};
use dioxus::desktop::Config;
use playout_shared::api::PlayOutApi;

use crate::styles;
use crate::window_local::WindowLocal;
use crate::{api_ctx, assets, dom, page};

/// The title of PlayOut's windows (index.html's `<title>`).
pub const WINDOW_TITLE: &str = "PlayOut";

/// The id of the element the UI is mounted in (index.html's `<div id="root">`; base.css and overlay.css style it).
pub const ROOT_ELEMENT_ID: &str = "root";

/// What the binary gives a window.
#[derive(Clone)]
pub struct WindowBoot {
    /// The API this window talks to (the in-process core, or the mock).
    pub api: Arc<dyn PlayOutApi>,
    /// The page's query string: `""` for PlayOut's window, `"?overlay=1"` for the overlay's,
    /// `"?overlay=1&ingame=1"` for the in-game overlay's, `"?mock=1"`, `"?screen=detail"`, ...
    pub search: String,
}

impl WindowBoot {
    pub fn new(api: Arc<dyn PlayOutApi>, search: impl Into<String>) -> Self {
        Self {
            api,
            search: search.into(),
        }
    }
}

/// The classes main.tsx put on `<html>` before the first paint: `overlay-window` for `?overlay=1` (the page must
/// not draw the app's background in a transparent window), plus `overlay-ingame` with `&ingame=1`.
pub fn html_class(search: &str) -> &'static str {
    let params = page::parse_search(search);
    let is = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .is_some_and(|(_, value)| value == "1")
    };
    match (is("overlay"), is("ingame")) {
        (true, true) => "overlay-window overlay-ingame",
        (true, false) => "overlay-window",
        _ => "",
    }
}

/// The `VirtualDom` of a window: `root` with `boot` as a root context ([`use_boot`] reads it).
pub fn virtual_dom(root: fn() -> Element, boot: WindowBoot) -> VirtualDom {
    VirtualDom::new(root).with_root_context(boot)
}

/// The desktop configuration every window starts from: the original page (`<div id="root">`, the stylesheets inline
/// in load order, the `<html>` classes of this window), no native menu bar, no WebView context menu, and a
/// background that matches the page (`--color-bg`, transparent for the overlay) so nothing flashes while it loads.
///
/// The binary adds what is its own: `.with_window(..)` (size, frame, transparency, always-on-top), the icon, the
/// data directory, and the `media` / `playout-music` protocols.
pub fn desktop_config(boot: &WindowBoot) -> Config {
    desktop_config_for_search(&boot.search)
}

/// [`desktop_config`] from the query string alone (a window without an API: a tool, a smoke test).
pub fn desktop_config_for_search(search: &str) -> Config {
    let class = html_class(search);
    let background = if class.is_empty() {
        (0x1f, 0x1f, 0x1f, 0xff) // tokens.css --color-bg, main/window.ts backgroundColor
    } else {
        (0, 0, 0, 0)
    };
    Config::new()
        .with_custom_index(styles::index_html(WINDOW_TITLE, class))
        .with_root_name(ROOT_ELEMENT_ID)
        .with_background_color(background)
        .with_menu(None)
        .with_disable_context_menu(true)
}

static BOOTED: WindowLocal<std::cell::Cell<bool>> = WindowLocal::new(|| std::cell::Cell::new(false));

/// Set the current window up from `boot`: its API (`api_ctx::api()`), its parameters (`page::search_param`), the
/// DOM bridge and the bundled images. Idempotent. [`use_boot`] calls it; a test may call it directly.
pub fn boot_window(boot: &WindowBoot) {
    if BOOTED.replace(true) {
        return;
    }
    page::set_search(&boot.search);
    api_ctx::provide_api(boot.api.clone());
    assets::install();
    dom::install();
}

/// The first hook of a window's root component: sets the window up from the [`WindowBoot`] the binary gave it and
/// returns it.
///
/// Panics when the window was not created through [`virtual_dom`] (there is no `WindowBoot` to read).
pub fn use_boot() -> WindowBoot {
    use_hook(|| {
        let boot = dioxus::core::try_consume_context::<WindowBoot>().unwrap_or_else(|| {
            panic!(
                "playout_ui::boot::use_boot(): this window has no WindowBoot. Create its VirtualDom with \
                 boot::virtual_dom(root, WindowBoot::new(api, search))."
            )
        });
        boot_window(&boot);
        boot
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overlay_windows_get_their_html_classes() {
        assert_eq!(html_class(""), "");
        assert_eq!(html_class("?mock=1"), "");
        assert_eq!(html_class("?overlay=1"), "overlay-window");
        assert_eq!(html_class("overlay=1&ingame=1"), "overlay-window overlay-ingame");
        // `ingame` alone is not the overlay (isIngameQuery wants both).
        assert_eq!(html_class("?ingame=1"), "");
    }
}
