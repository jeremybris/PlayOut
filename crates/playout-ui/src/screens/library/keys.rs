//! Focus-tree ids of the Library view (screens/library). The view is a focus boundary; the tab strip, the header
//! controls and the grid are containers inside it that remember their last focused child.

/// Focus key of the Library boundary container.
pub const LIBRARY_KEY: &str = "library";

/// Row id of the grid's GameCards: their focus keys are `card_focus_key(LIBRARY_ROW, game_id)`.
pub const LIBRARY_ROW: &str = "library";

pub const TABS_KEY: &str = "library:tabs";
pub const HEADER_KEY: &str = "library:header";
pub const SEARCH_KEY: &str = "library:search";
/// The playable-first button between the search and the Sort pill.
pub const PLAYABLE_KEY: &str = "library:playable";
/// The download queue button right of Playable first (opens the Quick panel at its downloads).
pub const QUEUE_KEY: &str = "library:queue";
/// The header's folder button (a tab with Platform / PC filters).
pub const FOLDERS_KEY: &str = "library:folders";
pub const SORT_KEY: &str = "library:sort";
pub const CATEGORY_KEY: &str = "library:category";
pub const GRID_KEY: &str = "library:grid";
pub const IMPORT_KEY: &str = "library:import";
/// The X right of the Filters pill (deletes the tab shown).
pub const DELETE_TAB_KEY: &str = "library:delete-tab";
/// The Power button right of the RB glyph at the top right (opens the Quick panel and its power menu).
pub const POWER_KEY: &str = "library:power";
/// The "+" at the end of the tab strip (adds a tab).
pub const ADD_TAB_KEY: &str = "library:add-tab";
/// The Settings tab's Settings menu (settings_tab.rs).
pub const SETTINGS_TAB_KEY: &str = "library:settings";

/// Focus key of one tab.
pub fn tab_focus_key(tab_id: &str) -> String {
    format!("library:tab:{tab_id}")
}

/// Grid rows rendered beyond each edge of the visible range (and around the focused row).
pub const ROW_OVERSCAN: usize = 1;

/// Grid rows mounted before the scroll viewport could be measured (first paint).
pub const INITIAL_ROWS: usize = 4;
