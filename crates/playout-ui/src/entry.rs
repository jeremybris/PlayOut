//! The root of every window: the port of main.tsx.
//!
//! The binary opens each window with [`Root`] and a `boot::WindowBoot` (see `boot`): PlayOut's own window with `""`,
//! the overlay's with `"?overlay=1"`, the in-game overlay's with `"?overlay=1&ingame=1"`.
//!
//! What importing a module did in the renderer is an `init()` here (UI_PORTING.md 7.4). [`init`] runs them in the
//! order the bundle evaluated the modules: `api::client::init` (it picks the core or the mock, before anything uses
//! the API), [`app::init`] (everything App.tsx imported), `i18n::follow_settings::init`, then what only
//! OverlayApp.tsx imported (`overlay::overlay_store::init`, `overlay::running_game::init`). Both kinds of window
//! evaluated all of them, as both loaded the one bundle.

use std::cell::Cell;

use dioxus::prelude::*;

use crate::app::{self, App};
use crate::boot::use_boot;
use crate::dom::{self, EventReply, ListenOptions, NodeRef};
use crate::input::focus::init_focus;
use crate::overlay::overlay_app::OverlayApp;
use crate::react::{use_mount, use_unmount};
use crate::state::library_tabs::flush_on_unload;
use crate::state::ui::hold_event_toasts;
use crate::window_local::WindowLocal;
use crate::{api, i18n, overlay, page};

/// `?overlay=1`: this page is the in-game overlay's transparent window (docs/home-overlay.md), not PlayOut's.
pub fn is_overlay_window() -> bool {
    page::search_param("overlay").as_deref() == Some("1")
}

/// The module body of main.tsx and of everything it imported: once per window, before its first component renders.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }

    api::client::init();
    app::init();
    // PlayOut's language follows Settings > System > Language from the first render on.
    i18n::follow_settings::init();
    overlay::overlay_store::init();
    overlay::running_game::init();

    // The focus engine must exist before the first use_focusable effect registers a component.
    init_focus();

    // The main window's event toasts wait for its parked notices (App asks for them first): the core keeps the events
    // of a return from parking as notices until then and may also send them live, and the state modules' listeners
    // (registered above) exist already. Set in the same task as those, before any event can arrive.
    if !is_overlay_window() {
        hold_event_toasts(None);
    }
    // PORT-NOTE: main.tsx put `overlay-window` (and `overlay-ingame`, for `&ingame=1`) on <html> here, before the first
    // paint. `boot::desktop_config` writes them into the page itself (`boot::html_class`), which is earlier still.
}

/// `createRoot(...).render(...)`: the app of this window.
// PORT-NOTE: StrictMode is left out. It only ran effects twice in development builds; Dioxus has no counterpart.
#[component]
pub fn Root() -> Element {
    // First hook: the API, the page's parameters, the DOM bridge and the images.
    use_boot();
    let overlay = use_hook(|| {
        init();
        is_overlay_window()
    });
    // `beforeunload` of the original for a window that closes (state/library_tabs.rs): its page is gone by then.
    use_unmount(flush_on_unload);

    // A link or file dropped onto the window must never navigate the document (the binary's navigation handler blocks
    // it too). Never removed: the listeners live as long as the page.
    use_mount(|| {
        for event in ["dragover", "drop"] {
            let _ = dom::listen_sync(
                NodeRef::document(),
                event,
                ListenOptions::DEFAULT,
                |_event| EventReply::PREVENT_DEFAULT,
            );
        }
    });

    if overlay {
        rsx! { OverlayApp {} }
    } else {
        rsx! { App {} }
    }
}
