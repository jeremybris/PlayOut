//! The port of useTabChoiceActive.ts.

use crate::lib::library_tabs::{has_tab_choice, TabChoice};
use crate::state::library_tabs::current_tab_filters;
use crate::state::settings::use_settings_store;
use crate::state::ui::use_ui_store;

/// Whether the Library's current tab (the first tab while the Settings tab is shown) has this developer, publisher or
/// genre on: a game page's button or chip for it shows it is on, and pressing it takes it off.
pub fn use_tab_choice_active(choice: &TabChoice) -> bool {
    let defs = use_settings_store(|s| {
        s.settings
            .as_deref()
            .and_then(|settings| settings.ui.library_tabs.clone())
    })
    .unwrap_or_default();
    let choice = choice.clone();
    use_ui_store(move |s| has_tab_choice(current_tab_filters(&s.library, &defs).as_ref(), &choice))
}
