//! The Settings menu's rule for controls whose value a controller changed with left / right: there those two directions
//! belong to the focus engine, so Left always leads back to the section list, and A opens a scrollable list of the
//! options instead. Elsewhere (the in-game overlay, the Quick panel, the Edit sheet) the controls keep left / right.

use dioxus::prelude::*;

#[derive(Clone, Copy)]
struct OptionMenus;

/// The controls below this component open lists.
pub fn use_option_menus_provider() {
    use_context_provider(|| OptionMenus);
}

/// Whether this control is in the Settings menu, and so opens a list.
pub fn use_option_menus() -> bool {
    use_hook(|| try_consume_context::<OptionMenus>().is_some())
}
