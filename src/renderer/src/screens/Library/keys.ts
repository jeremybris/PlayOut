/**
 * Focus-tree ids of the Library view (screens/Library). The view is a Norigin focus boundary; the tab
 * strip, the header controls and the grid are containers inside it that remember their last focused child.
 * Kept out of the component files so React fast-refresh keeps working.
 */

/** Focus key of the Library boundary container. */
export const LIBRARY_KEY = 'library'

/** Row id of the grid's GameCards: their focus keys are cardFocusKey(LIBRARY_ROW, gameId). */
export const LIBRARY_ROW = 'library'

export const TABS_KEY = 'library:tabs'
export const HEADER_KEY = 'library:header'
export const SEARCH_KEY = 'library:search'
/** The playable-first button between the search and the Sort pill. */
export const PLAYABLE_KEY = 'library:playable'
/** The download queue button right of Playable first (opens the Quick panel at its downloads). */
export const QUEUE_KEY = 'library:queue'
/** The header's folder button (a tab with Platform / PC filters). */
export const FOLDERS_KEY = 'library:folders'
export const SORT_KEY = 'library:sort'
export const CATEGORY_KEY = 'library:category'
export const GRID_KEY = 'library:grid'
export const IMPORT_KEY = 'library:import'
/** The X right of the Filters pill (deletes the tab shown). */
export const DELETE_TAB_KEY = 'library:delete-tab'
/** The Power button right of the X (opens the Quick panel and its power menu). */
export const POWER_KEY = 'library:power'
/** The Settings tab's header row: just the Power button, at the top right. */
export const SETTINGS_HEADER_KEY = 'library:settings-header'
/** The "+" at the end of the tab strip (adds a tab). */
export const ADD_TAB_KEY = 'library:add-tab'
/** The Settings tab's Settings menu (SettingsTab.tsx). */
export const SETTINGS_TAB_KEY = 'library:settings'

/** Focus key of one tab. */
export function tabFocusKey(tabId: string): string {
  return `library:tab:${tabId}`
}

/** Grid rows rendered beyond each edge of the visible range (and around the focused row). */
export const ROW_OVERSCAN = 1

/** Grid rows mounted before the scroll viewport could be measured (first paint). */
export const INITIAL_ROWS = 4
