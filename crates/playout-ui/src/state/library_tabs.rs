//! The Library's saved tabs (settings.ui.library_tabs) and the live view (ui store `library`): the active tab's filters
//! and sort are copied into the view when the tab is shown, and every change to them is written back to the tab, so each
//! tab keeps its own between sessions, its search text included. The active tab (ui.library_tab) and each tab's focused
//! card (ui.library_positions) are saved too. The port of state/libraryTabs.ts.
//!
//! Importing the module subscribed to the settings store and to the window's unload: [`init`].

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::future::Future;
use std::panic::resume_unwind;

use futures::future::{FutureExt, LocalBoxFuture};
use indexmap::IndexMap;
use playout_shared::translate_vars;
use playout_shared::types::{
    LibraryScrollPosition, LibraryTabDef, LibraryTabFilters, PlayOutEventName, Settings,
    SettingsPatch, UiSettingsPatch,
};

use super::settings::{current_settings, SETTINGS_STORE};
use super::ui::{LibraryFilters, LibraryFiltersPatch, ToastKind, UI_STORE};
use crate::api_ctx;
use crate::dom::{self, ListenOptions, NodeRef};
use crate::i18n::tv;
use crate::lib::format::intl::{js_round, js_slice_to, js_trim};
use crate::lib::library_tabs::{
    migrate_tab_def, migrate_tabs, neighbour_after_removal, new_tab_def, same_tab_filters,
    savable_tabs, tab_filters_of, toggled_choice, NewTabDefOptions, TabChoice, MAX_LIBRARY_TABS_UI,
};
use crate::lib::library_view::{LibraryTab, LIBRARY_SETTINGS_TAB};
use crate::lib::overlay_page::is_overlay_page;
use crate::rt::{self, Timer};
use crate::store::Shared;
use crate::window_local::WindowLocal;

/// A focused card is saved this long after the last move, not on every card the focus passes.
const POSITION_SAVE_DELAY_MS: u64 = 1500;
/// Filter and sort changes are saved after this pause (a burst of picks writes settings.json once).
const TAB_SAVE_DELAY_MS: u64 = 400;

/// The user's tabs; empty until settings are loaded and the first run has made them.
pub fn library_tab_defs() -> Vec<LibraryTabDef> {
    current_settings()
        .ui
        .library_tabs
        .clone()
        .unwrap_or_default()
}

/// The longest search kept with a tab (the core's settings schema, a tab's query).
const MAX_SAVED_QUERY: usize = 200;
/// The longest game id a saved position keeps (the core's settings schema, ui.library_positions).
const MAX_SAVED_POSITION: usize = 300;
/// The longest tab id settings keep.
const MAX_SAVED_TAB_ID: usize = 100;

/// JS `text.length`.
fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The filters of a view, as a tab holds them.
fn filters_of_view(view: &LibraryFilters) -> LibraryTabFilters {
    LibraryTabFilters {
        platforms: view.platforms.clone(),
        stores: view.stores.clone(),
        genres: view.genres.clone(),
        eras: view.eras.clone(),
        tags: view.tags.clone(),
        sizes: view.sizes.clone(),
        hltb: view.hltb.clone(),
        difficulty: Some(view.difficulty.clone()),
        reviews: Some(view.reviews.clone()),
        controls: view.controls.clone(),
        players: view.players.clone(),
        online: view.online.clone(),
        hidden: view.hidden,
        favorites: view.favorites,
        recomp: view.recomp,
        developers: Some(view.developers.clone()),
        publishers: Some(view.publishers.clone()),
        custom: Some(view.custom.clone()),
    }
}

/// What a tab puts into the view: its filters, sort and search.
fn view_of(def: &LibraryTabDef) -> LibraryFiltersPatch {
    let filters = tab_filters_of(&def.filters);
    LibraryFiltersPatch {
        sort: Some(def.sort),
        sort_reversed: Some(def.sort_reversed),
        playable_first: Some(def.playable_first),
        query: Some(def.query.clone().unwrap_or_default()),
        ..filters_patch(&def.id, filters)
    }
}

/// `filters` on tab `tab`, as a change of the view.
fn filters_patch(tab: &str, filters: LibraryTabFilters) -> LibraryFiltersPatch {
    LibraryFiltersPatch {
        tab: Some(tab.to_string()),
        platforms: Some(filters.platforms),
        genres: Some(filters.genres),
        tags: Some(filters.tags),
        stores: Some(filters.stores),
        eras: Some(filters.eras),
        sizes: Some(filters.sizes),
        hltb: Some(filters.hltb),
        controls: Some(filters.controls),
        players: Some(filters.players),
        online: Some(filters.online),
        hidden: Some(filters.hidden),
        favorites: Some(filters.favorites),
        recomp: Some(filters.recomp),
        // A saved tab leaves empty lists out: the view's are replaced, not kept from the tab shown before.
        developers: Some(filters.developers.unwrap_or_default()),
        publishers: Some(filters.publishers.unwrap_or_default()),
        difficulty: Some(filters.difficulty.unwrap_or_default()),
        reviews: Some(filters.reviews.unwrap_or_default()),
        custom: Some(filters.custom.unwrap_or_default()),
        ..Default::default()
    }
}

static TABS_TIMER: WindowLocal<Cell<Option<Timer>>> = WindowLocal::new(|| Cell::new(None));
static PENDING_TABS: WindowLocal<RefCell<Option<Vec<LibraryTabDef>>>> =
    WindowLocal::new(|| RefCell::new(None));

/// Whether tab changes are written to settings.json: off when the settings could not be loaded (the store holds the
/// defaults, and a write would replace the saved tabs with the ones made in memory for this session).
static PERSIST: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(true));

/// Stop the timer of `timer`, if one runs; whether one did.
fn stop_timer(timer: &'static WindowLocal<Cell<Option<Timer>>>) -> bool {
    let running = timer.replace(None);
    rt::clear_timeout(running);
    running.is_some()
}

/// Change the ui settings of the store, in memory only.
fn set_ui_in_memory(settings: &Settings, patch: &UiSettingsPatch) {
    let mut next = settings.clone();
    patch.apply_to(&mut next.ui);
    SETTINGS_STORE.set_state(|s| s.settings = Some(Shared::new(next)));
}

/// Set while [`flush_on_unload`] writes: the window may be gone before a task of its own gets its turn.
static CALL_AT_ONCE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// Write ui settings, or only change them in memory while [`PERSIST`] is off.
fn write_ui(patch: UiSettingsPatch) {
    if PERSIST.get() {
        let mut saving = Box::pin(SETTINGS_STORE.update(SettingsPatch {
            ui: Some(patch),
            ..Default::default()
        }));
        // The first poll makes the call; the core finishes it without the window, as main did an invoke.
        if CALL_AT_ONCE.get() && saving.as_mut().now_or_never().is_some() {
            return;
        }
        // The store says it when a save fails.
        rt::spawn_detached(async move {
            saving.await;
        });
        return;
    }
    let settings = SETTINGS_STORE.with(|s| s.settings.clone());
    if let Some(settings) = settings {
        set_ui_in_memory(&settings, &patch);
    }
}

/// The ui patch that replaces the tabs.
fn tabs_patch(defs: Vec<LibraryTabDef>) -> UiSettingsPatch {
    UiSettingsPatch {
        library_tabs: Some(Some(defs)),
        ..Default::default()
    }
}

/// Save the tabs (now, or after TAB_SAVE_DELAY_MS for a burst of filter picks: `delayed`); the settings store updates at
/// once.
fn save_tabs(given: &[LibraryTabDef], delayed: bool) {
    let settings = SETTINGS_STORE.with(|s| s.settings.clone());
    let Some(settings) = settings else {
        return;
    };
    // Empty developer / publisher lists are left out: a tab without them stays what an older paired PC accepts.
    let defs = savable_tabs(given);
    if !delayed {
        stop_timer(&TABS_TIMER);
        PENDING_TABS.set(None);
        write_ui(tabs_patch(defs));
        return;
    }
    // Optimistic in memory now; one write for the burst. Pending first: the store's subscriber (init) puts the pending
    // tabs back over any other.
    PENDING_TABS.set(Some(defs.clone()));
    set_ui_in_memory(&settings, &tabs_patch(defs));
    stop_timer(&TABS_TIMER);
    TABS_TIMER.set(Some(rt::set_timeout(TAB_SAVE_DELAY_MS, || {
        TABS_TIMER.set(None);
        if let Some(defs) = PENDING_TABS.take() {
            write_ui(tabs_patch(defs));
        }
    })));
}

/// A settings write that was already on its way returns settings without the tabs waiting for their pause: they are put
/// back, so the strip and the next change never work from the older tabs.
// PORT-NOTE: the original compared the two lists by object identity; the tabs are plain values here, compared by content.
fn put_pending_tabs_back(settings: Option<&Shared<Settings>>) {
    let (Some(settings), Some(pending)) = (settings, PENDING_TABS.cloned()) else {
        return;
    };
    if settings.ui.library_tabs.as_ref() != Some(&pending) {
        set_ui_in_memory(settings, &tabs_patch(pending));
    }
}

/// Remember which tab is shown, for the next start.
fn save_active(id: &str) {
    if current_settings().ui.library_tab == id {
        return;
    }
    write_ui(UiSettingsPatch {
        library_tab: Some(id.to_string()),
        ..Default::default()
    });
}

/// Show a tab: its filters and sort in the view, its position remembered. 'settings' shows the Settings tab.
pub fn activate_tab(id: &str) {
    if id == LIBRARY_SETTINGS_TAB {
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            tab: Some(id.to_string()),
            ..Default::default()
        });
        save_active(id);
        return;
    }
    let defs = library_tab_defs();
    let Some(def) = defs.iter().find(|d| d.id == id).or_else(|| defs.first()) else {
        return;
    };
    UI_STORE.set_library_filters(view_of(def));
    save_active(&def.id);
}

/// Change the active tab's filters or sort: the view changes at once, the tab is saved after a short pause. On the
/// Settings tab (no filters) nothing happens.
pub fn update_active_tab(patch: LibraryFiltersPatch) {
    UI_STORE.set_library_filters(patch);
    // The view is the shown tab as the user sees it: the tab is saved as the view stands, so no change is lost to a
    // stale copy of the tabs.
    let state = UI_STORE.get_state();
    let view = &state.library;
    let mut defs = library_tab_defs();
    let Some(def) = defs.iter_mut().find(|d| d.id == view.tab) else {
        return;
    };
    let query = js_slice_to(&view.query, MAX_SAVED_QUERY);
    *def = LibraryTabDef {
        id: view.tab.clone(),
        filters: tab_filters_of(&filters_of_view(view)),
        sort: view.sort,
        sort_reversed: view.sort_reversed,
        playable_first: view.playable_first,
        query: (!js_trim(query).is_empty()).then(|| query.to_string()),
    };
    save_tabs(&defs, true);
}

/// The options of [`add_tab`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddTabOptions {
    /// Show the new tab. Default true.
    pub show: Option<bool>,
}

/// Add a tab (All Games on Title A–Z, playable games first, unless given) at the right end, and show it unless `show` is
/// false (Settings > Library adds without leaving the Settings menu). `None` when there are MAX_LIBRARY_TABS_UI tabs
/// already.
pub fn add_tab(
    def: Option<LibraryTabDef>,
    options: Option<AddTabOptions>,
) -> Option<LibraryTabDef> {
    let mut defs = library_tab_defs();
    if !RESTORED.get() || defs.len() >= MAX_LIBRARY_TABS_UI {
        return None;
    }
    let def = def.unwrap_or_else(|| new_tab_def(NewTabDefOptions::default(), None));
    defs.push(def.clone());
    save_tabs(&defs, false);
    if options.unwrap_or_default().show.unwrap_or(true) {
        activate_tab(&def.id);
    }
    Some(def)
}

/// Remove a tab; the one to its right (else left) takes its place when it was shown. The last tab cannot be removed:
/// there is always one.
pub fn delete_tab(id: &str) -> bool {
    let mut defs = library_tab_defs();
    if !RESTORED.get() || defs.len() <= 1 || !defs.iter().any(|d| d.id == id) {
        return false;
    }
    let neighbour = neighbour_after_removal(&defs, id);
    defs.retain(|d| d.id != id);
    save_tabs(&defs, false);
    forget_position(id);
    if UI_STORE.with(|s| s.library.tab == id) {
        if let Some(neighbour) = neighbour {
            activate_tab(&neighbour);
        }
    }
    true
}

/// Replace the tabs (Settings > Library: order, filters and sort edited there). The shown tab's filters are reloaded when
/// they changed; a shown tab that went away hands over to its neighbour.
pub fn set_tabs(defs: &[LibraryTabDef]) {
    if !RESTORED.get() {
        return;
    }
    let before = library_tab_defs();
    save_tabs(defs, false);
    reconcile_view(&before, defs);
}

/// Replace the tabs together with other settings in one write (deleting a custom filter: the filter and the tabs that
/// picked it go in the same settings patch, so a failed or interrupted write never leaves one without the other). A tab
/// change waiting for its pause is folded in (`defs` is built from the tabs as they stand, pending ones included). The
/// shown tab's filters are reloaded when they changed. Resolves to whether it was saved. `also`: the other settings (its
/// `ui` is not used).
///
/// PORT-NOTE: not an `async fn`, so that the change shows at once, as it did when the promise was made; the returned
/// future is the save.
pub fn set_tabs_with(
    defs: Vec<LibraryTabDef>,
    also: SettingsPatch,
) -> impl Future<Output = bool> + 'static {
    fn saving(patch: SettingsPatch) -> LocalBoxFuture<'static, bool> {
        SETTINGS_STORE.update(patch).boxed_local()
    }
    let also = SettingsPatch { ui: None, ..also };
    if !RESTORED.get() || SETTINGS_STORE.with(|s| s.settings.is_none()) {
        return saving(also);
    }
    let before = library_tab_defs();
    stop_timer(&TABS_TIMER);
    PENDING_TABS.set(None);
    let tabs = tabs_patch(savable_tabs(&defs));
    let saved = if PERSIST.get() {
        saving(SettingsPatch {
            ui: Some(tabs),
            ..also
        })
    } else {
        write_ui(tabs);
        saving(also)
    };
    reconcile_view(&before, &defs);
    saved
}

/// The tabs went from `before` to `after`: the shown tab's filters are reloaded when they changed, and a shown tab that
/// went away hands over to its neighbour (else the first tab). Nothing is saved.
fn reconcile_view(before: &[LibraryTabDef], after: &[LibraryTabDef]) {
    let active = UI_STORE.with(|s| s.library.tab.clone());
    if active == LIBRARY_SETTINGS_TAB {
        return;
    }
    let Some(now) = after.iter().find(|d| d.id == active) else {
        let neighbour = neighbour_after_removal(before, &active)
            .filter(|id| after.iter().any(|d| d.id == *id))
            .or_else(|| after.first().map(|d| d.id.clone()));
        if let Some(neighbour) = neighbour {
            activate_tab(&neighbour);
        }
        return;
    };
    let same = before.iter().find(|d| d.id == active).is_some_and(|was| {
        same_tab_filters(&was.filters, &now.filters)
            && was.sort == now.sort
            && was.sort_reversed == now.sort_reversed
            && was.playable_first == now.playable_first
    });
    if !same {
        UI_STORE.set_library_filters(view_of(now));
    }
}

/// The tabs as this module last saw them in the settings store.
static SEEN_TABS: WindowLocal<RefCell<Option<Vec<LibraryTabDef>>>> =
    WindowLocal::new(|| RefCell::new(None));

/// Tabs that changed from outside this window (another PC's, taken by the Library tabs sync, arrive with the core's
/// settings event): the shown view follows them, as it does an edit in Settings > Library. This window's own edits have
/// already updated the view (and a delayed one is still pending: its tabs win).
fn follow_changed_tabs() {
    // The store as it stands (the subscriber before this one may have just put pending tabs back).
    let settings = SETTINGS_STORE.with(|s| s.settings.clone());
    let tabs = settings
        .as_ref()
        .and_then(|settings| settings.ui.library_tabs.as_ref());
    // PORT-NOTE: compared by content, not by object identity: equal tabs leave the view alone either way.
    if SEEN_TABS.with_ref(|seen| seen.as_ref() == tabs) {
        return;
    }
    let before = SEEN_TABS.replace(tabs.cloned());
    if !RESTORED.get() || PENDING_TABS.with_ref(Option::is_some) {
        return;
    }
    if let (Some(before), Some(tabs)) = (before, tabs.filter(|tabs| !tabs.is_empty())) {
        reconcile_view(&before, tabs);
    }
}

// ---- positions ------------------------------------------------------------------------------------------------------

static POSITIONS_TIMER: WindowLocal<Cell<Option<Timer>>> = WindowLocal::new(|| Cell::new(None));

/// The ids of the user's tabs.
fn known_tabs() -> HashSet<String> {
    library_tab_defs().into_iter().map(|d| d.id).collect()
}

/// The positions to save now: those of the tabs there are, the Settings tab's included.
fn positions_to_save() -> IndexMap<String, String> {
    let mut known = known_tabs();
    known.insert(LIBRARY_SETTINGS_TAB.to_string());
    savable_positions(&UI_STORE.with(|s| s.library_focus.clone()), Some(&known))
}

fn write_positions(positions: IndexMap<String, String>) {
    write_ui(UiSettingsPatch {
        library_positions: Some(positions),
        ..Default::default()
    });
}

fn write_scroll(scroll: IndexMap<String, LibraryScrollPosition>) {
    write_ui(UiSettingsPatch {
        library_scroll: Some(scroll),
        ..Default::default()
    });
}

/// Remember the focused card of a tab: in the view at once, in settings after the focus rests.
pub fn remember_position(tab: &str, game_id: &str) {
    UI_STORE.remember_library_focus(tab, game_id);
    stop_timer(&POSITIONS_TIMER);
    POSITIONS_TIMER.set(Some(rt::set_timeout(POSITION_SAVE_DELAY_MS, || {
        POSITIONS_TIMER.set(None);
        let next = positions_to_save();
        if next != current_settings().ui.library_positions {
            write_positions(next);
        }
    })));
}

fn forget_position(id: &str) {
    let ui = UI_STORE.get_state();
    if ui.library_scroll.contains_key(id) {
        UI_STORE.remember_library_scroll(id, None);
        write_scroll(savable_scroll(
            &UI_STORE.with(|s| s.library_scroll.clone()),
            None,
        ));
    }
    if !ui.library_focus.contains_key(id) {
        return;
    }
    let rest = ui.library_focus.updated(|focus| {
        focus.shift_remove(id);
    });
    UI_STORE.set_state(|s| s.library_focus = rest.clone());
    write_positions(savable_positions(&rest, None));
}

static SCROLL_TIMER: WindowLocal<Cell<Option<Timer>>> = WindowLocal::new(|| Cell::new(None));

/// Remember how far a tab's grid is scrolled (`None`: at the top): in the view at once, so switching tabs keeps it, and
/// in settings once the scrolling rests, so the next session opens there too.
pub fn remember_scroll(tab: &str, position: Option<LibraryScrollPosition>) {
    UI_STORE.remember_library_scroll(tab, position);
    stop_timer(&SCROLL_TIMER);
    SCROLL_TIMER.set(Some(rt::set_timeout(POSITION_SAVE_DELAY_MS, || {
        SCROLL_TIMER.set(None);
        save_scroll();
    })));
}

fn save_scroll() {
    let next = savable_scroll(
        &UI_STORE.with(|s| s.library_scroll.clone()),
        Some(&known_tabs()),
    );
    if next != current_settings().ui.library_scroll {
        write_scroll(next);
    }
}

/// The scroll positions settings can keep (known tabs, ids within the schema's lengths, whole pixels).
fn savable_scroll(
    scroll: &IndexMap<String, LibraryScrollPosition>,
    known: Option<&HashSet<String>>,
) -> IndexMap<String, LibraryScrollPosition> {
    scroll
        .iter()
        .filter(|(id, p)| {
            known.is_none_or(|known| known.contains(*id))
                && js_len(&p.game_id) <= MAX_SAVED_POSITION
                && js_len(id) <= MAX_SAVED_TAB_ID
        })
        .map(|(id, p)| {
            let position = LibraryScrollPosition {
                game_id: p.game_id.clone(),
                offset: js_round(p.offset).clamp(0.0, 10_000.0),
            };
            (id.clone(), position)
        })
        .collect()
}

/// The positions settings can keep: those of known tabs (all when `known` is not given) whose game id fits the schema
/// (300 characters; a manual game's id holds its whole exe path and can be longer).
fn savable_positions(
    positions: &IndexMap<String, String>,
    known: Option<&HashSet<String>>,
) -> IndexMap<String, String> {
    positions
        .iter()
        .filter(|(id, game)| {
            known.is_none_or(|known| known.contains(*id))
                && js_len(game) <= MAX_SAVED_POSITION
                && js_len(id) <= MAX_SAVED_TAB_ID
        })
        .map(|(id, game)| (id.clone(), game.clone()))
        .collect()
}

/// Write what is waiting for its pause at once: the tabs and the positions. Called before the window goes (close,
/// reload, the power menu), so the last filter pick or card is not lost.
pub fn flush_library_tabs() {
    if stop_timer(&TABS_TIMER) {
        if let Some(defs) = PENDING_TABS.take() {
            write_ui(tabs_patch(defs));
        }
    }
    if stop_timer(&POSITIONS_TIMER) {
        write_positions(positions_to_save());
    }
    if stop_timer(&SCROLL_TIMER) {
        save_scroll();
    }
}

/// Set by 'window:unloading' (the core's window park), sent only once a park goes ahead, right before the parked page
/// loads: the saves were written at 'window:parking', and the unload that follows must not write again (its call would
/// reach the core from the parked page, which the core refuses). A park called off sends no 'window:unloading', so the
/// page's next real unload still saves.
static UNLOADING_FOR_PARK: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// The page unloads (beforeunload, pagehide): the pending saves are written, unless a park already wrote them.
///
/// PORT-NOTE: also called by `entry::Root` when its window ends: the page's own events reach Rust as messages, which a
/// page that is going away may no longer deliver.
pub fn flush_on_unload() {
    if UNLOADING_FOR_PARK.get() {
        return;
    }
    CALL_AT_ONCE.set(true);
    flush_library_tabs();
    CALL_AT_ONCE.set(false);
}

/// 'window:unloading': the parked page loads next; the saves are written now and not again at the unload.
pub fn on_window_unloading() {
    flush_library_tabs();
    UNLOADING_FOR_PARK.set(true);
}

/// What importing the module did: follow the settings store's tabs, and write what waits before the window goes. Runs
/// once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window. In this order: follow_changed_tabs reads what the first one left.
    let _ = SETTINGS_STORE.subscribe(|state, _| put_pending_tabs_back(state.settings.as_ref()));
    let _ = SETTINGS_STORE.subscribe(|_, _| follow_changed_tabs());
    for event in ["beforeunload", "pagehide"] {
        let _ = dom::listen(NodeRef::window(), event, ListenOptions::DEFAULT, |_event| {
            flush_on_unload()
        });
    }
    // Only the main window's page is parked; the overlay pages load this module too and ignore it.
    if !is_overlay_page() {
        let _ = api_ctx::on(PlayOutEventName::WindowParking, |_| flush_library_tabs());
        let _ = api_ctx::on(PlayOutEventName::WindowUnloading, |_| on_window_unloading());
    }
}

// ---- start ----------------------------------------------------------------------------------------------------------

static RESTORED: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));

/// The options of [`restore_library_tabs`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreLibraryTabsOptions {
    /// Write tab changes to settings.json. Default true.
    pub save: Option<bool>,
}

/// Once settings and the library are loaded: make the tabs on the first run (from the platform tabs earlier versions
/// showed, `legacy_tabs`), then show the tab of the last session with each tab's saved position. Runs once a session.
pub fn restore_library_tabs(legacy_tabs: &[LibraryTab], options: RestoreLibraryTabsOptions) {
    if RESTORED.get() {
        return;
    }
    let settings = SETTINGS_STORE.with(|s| s.settings.clone());
    let Some(settings) = settings else {
        return;
    };
    RESTORED.set(true);
    PERSIST.set(options.save.unwrap_or(true));
    // `try { .. } finally { .. }`.
    let done = playout_shared::panics::catch_panic(|| restore_tabs(&settings, legacy_tabs));
    // PlayOut opens on the Library at that tab (App waits for this, so no other tab shows first). Set even should the
    // restore panic, so the start-up spinner never stays.
    UI_STORE.set_state(|s| s.library_ready = true);
    if let Err(panic) = done {
        resume_unwind(panic);
    }
}

fn restore_tabs(settings: &Settings, legacy_tabs: &[LibraryTab]) {
    let saved = settings.ui.library_tabs.as_deref().unwrap_or_default();
    let defs = if saved.is_empty() {
        let defs = migrate_tabs(legacy_tabs);
        save_tabs(&defs, false);
        defs
    } else {
        // Tabs saved on the removed Playable First sort, or before the playable-first button (lib/library_tabs.rs).
        let migrated: Vec<LibraryTabDef> = saved.iter().map(migrate_tab_def).collect();
        if migrated != saved {
            save_tabs(&migrated, false);
        }
        migrated
    };
    UI_STORE.set_state(|s| {
        // The saved places, under those of this session.
        let mut focus = settings.ui.library_positions.clone();
        focus.extend(s.library_focus.iter().map(|(k, v)| (k.clone(), v.clone())));
        let mut scroll = settings.ui.library_scroll.clone();
        scroll.extend(s.library_scroll.iter().map(|(k, v)| (k.clone(), v.clone())));
        s.library_focus = Shared::new(focus);
        s.library_scroll = Shared::new(scroll);
    });
    let last = settings.ui.library_tab.as_str();
    if last == LIBRARY_SETTINGS_TAB || defs.iter().any(|d| d.id == last) {
        activate_tab(last);
    } else {
        // `defs` is never empty: migrate_tabs always makes the All Games tab.
        activate_tab(&defs[0].id);
    }
}

/// Tests: forget that the tabs were restored.
pub fn reset_library_tabs_for_tests() {
    RESTORED.set(false);
    PERSIST.set(true);
    UI_STORE.set_state(|s| s.library_ready = false);
    stop_timer(&TABS_TIMER);
    stop_timer(&POSITIONS_TIMER);
    stop_timer(&SCROLL_TIMER);
    PENDING_TABS.set(None);
    SEEN_TABS.set(None);
    UNLOADING_FOR_PARK.set(false);
}

/// A game page's store chip (_Owned on <Store>_): the Library on a tab with just that filter, the card of `game_id`
/// focused. A tab with exactly those filters is reused (its sort kept); otherwise one is added, so no tab of the user's
/// has its filters overwritten.
pub fn show_choice_in_library(choice: &LibraryTabFilters, game_id: &str) {
    if !RESTORED.get() {
        return;
    }
    let filters = tab_filters_of(choice);
    let mut defs = library_tab_defs();
    let existing = defs
        .iter()
        .position(|d| same_tab_filters(&d.filters, &filters));
    // The search is cleared on that tab, so the game is sure to show.
    let def = match existing {
        Some(at) => {
            defs[at].query = None;
            defs[at].clone()
        }
        None if defs.len() >= MAX_LIBRARY_TABS_UI => {
            UI_STORE.toast(
                &tv(
                    "state.libraryTabs.tooMany",
                    translate_vars! { "count" => MAX_LIBRARY_TABS_UI as i64 },
                ),
                Some(ToastKind::Info),
                None,
            );
            return;
        }
        None => {
            let def = new_tab_def(
                NewTabDefOptions {
                    filters: Some(filters),
                    ..Default::default()
                },
                None,
            );
            defs.push(def.clone());
            def
        }
    };
    save_tabs(&defs, false);
    UI_STORE.show_in_library(view_of(&def), Some(game_id), &def.id);
    // The tab opens on that game: its saved scroll goes from settings too, not only from the view.
    remember_scroll(&def.id, None);
    save_active(&def.id);
}

/// The filters of the Library's current tab: the view's while a tab of the user's is shown (it is ahead of the saved tab
/// during the save's pause), else (the Settings tab) the first tab's, which a game page's buttons change then.
pub fn current_tab_filters(
    view: &LibraryFilters,
    defs: &[LibraryTabDef],
) -> Option<LibraryTabFilters> {
    if defs.iter().any(|d| d.id == view.tab) {
        return Some(filters_of_view(view));
    }
    defs.first().map(|d| d.filters.clone())
}

/// A game page's developer or publisher button, or a genre / tag chip: the choice is added to the Library's current tab
/// (the first tab when the Settings tab is shown), with every other filter of the tab kept, so the filters combine;
/// pressed again while the tab has it, only that choice goes. Saved with the tab. Either way the Library opens on that
/// tab with the game's card focused, when `shows` (state/library_shown.rs library_shows_game: the Library's own
/// filtering) says the tab now shows it; when it does not (a hidden game with Show hidden off, a PC game's developer on
/// a PS2 tab), no card is asked for and the Library keeps its own focus. Without `shows` the card is taken as shown.
pub fn toggle_tab_choice(
    choice: &TabChoice,
    game_id: &str,
    shows: Option<&dyn Fn(&LibraryFilters) -> bool>,
) {
    if !RESTORED.get() {
        return;
    }
    let empty = match choice {
        TabChoice::Genre { id } => id.is_empty(),
        TabChoice::Developer { name } | TabChoice::Publisher { name } => js_trim(name).is_empty(),
    };
    if empty {
        return;
    }
    let shown = UI_STORE.with(|s| s.library.tab.clone());
    let defs = library_tab_defs();
    let Some(def) = defs.iter().find(|d| d.id == shown).or_else(|| defs.first()) else {
        return;
    };
    if shown != def.id {
        activate_tab(&def.id);
    }
    let change = toggled_choice(&UI_STORE.with(|s| filters_of_view(&s.library)), choice);
    update_active_tab(LibraryFiltersPatch {
        developers: change.developers,
        publishers: change.publishers,
        tags: change.tags,
        ..Default::default()
    });
    // The tab is opened as it now stands (its filters, sort and search), on this game when it shows there.
    let state = UI_STORE.get_state();
    let view = &state.library;
    let on_tab = shows.is_none_or(|shows| shows(view));
    UI_STORE.show_in_library(
        LibraryFiltersPatch {
            sort: Some(view.sort),
            sort_reversed: Some(view.sort_reversed),
            playable_first: Some(view.playable_first),
            query: Some(view.query.clone()),
            ..filters_patch(&view.tab, filters_of_view(view))
        },
        on_tab.then_some(game_id),
        &def.id,
    );
    if on_tab {
        remember_scroll(&def.id, None);
    }
}
