//! The port of libraryTabs.test.ts.

use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::Arc;

use dioxus::core::{Element, VNode};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    LibraryScrollPosition, LibrarySortId, LibraryTabDef, LibraryTabFilters, Settings, UiSettings,
};
use serde_json::json;

use super::install_queue_tests::api::TestApi;
use super::library_tabs::{self as tabs, AddTabOptions, RestoreLibraryTabsOptions};
use super::settings::{receive_settings, SETTINGS_STORE};
use super::ui::{LibraryFilters, LibraryFiltersPatch, UI_STORE};
use crate::lib::library_tabs::{
    has_tab_choice, migrate_saved_tab_def, new_tab_def, NewTabDefOptions, TabChoice,
};
use crate::lib::library_view::{LibraryTab, LIBRARY_ALL_TAB, LIBRARY_SETTINGS_TAB};
use crate::react::use_unmount;
use crate::store::Shared;
use crate::testing::{advance, settle, ui_test, ui_test_with_root};

/// The settings API answers with the patch merged into what it last saved (the core's role).
struct SetUp {
    api: Arc<TestApi>,
    saved: Arc<Mutex<Settings>>,
}

impl SetUp {
    /// `beforeEach`: the module imported, nothing restored, the All Games tab shown.
    fn new() -> Self {
        let api = TestApi::provide();
        tabs::init();
        let saved = Arc::new(Mutex::new(default_settings()));
        api.update_settings.always({
            let saved = saved.clone();
            move |patch| {
                let mut saved = saved.lock();
                patch.apply_to(&mut saved);
                Ok(saved.clone())
            }
        });
        tabs::reset_library_tabs_for_tests();
        UI_STORE.set_state(|s| s.library_focus = Shared::default());
        UI_STORE.set_library_filters(LibraryFiltersPatch {
            tab: Some(LIBRARY_ALL_TAB.to_string()),
            ..Default::default()
        });
        Self { api, saved }
    }

    /// The default settings with these changes, as saved and as loaded.
    fn set_settings(&self, change: impl FnOnce(&mut UiSettings)) {
        let mut settings = default_settings();
        change(&mut settings.ui);
        *self.saved.lock() = settings.clone();
        SETTINGS_STORE.set_state(|s| {
            s.settings = Some(Shared::new(settings));
            s.loaded = true;
        });
    }

    fn set_tabs(&self, defs: Vec<LibraryTabDef>, shown: &str) {
        self.set_settings(|ui| {
            ui.library_tabs = Some(defs);
            ui.library_tab = shown.to_string();
        });
    }

    /// Tabs a and b with no filters, a shown; restored.
    fn with_a_and_b() -> Self {
        let set_up = Self::new();
        set_up.set_tabs(vec![plain("a"), plain("b")], "a");
        restore();
        set_up
    }

    /// Tab a with a genre and a store, tab b with no filters, b shown; restored.
    fn with_filters_on_a() -> Self {
        let set_up = Self::new();
        let a = LibraryTabFilters {
            tags: strings(&["rpg"]),
            stores: strings(&["steam"]),
            ..Default::default()
        };
        set_up.set_tabs(vec![filtered(a, "a"), plain("b")], "b");
        restore();
        set_up
    }

    fn saved_ui(&self) -> UiSettings {
        self.saved.lock().ui.clone()
    }

    fn saved_tabs(&self) -> Vec<LibraryTabDef> {
        self.saved_ui().library_tabs.expect("saved tabs")
    }

    /// The writes that changed the tabs.
    fn tab_writes(&self) -> usize {
        self.api
            .update_settings
            .calls()
            .iter()
            .filter(|patch| {
                patch
                    .ui
                    .as_ref()
                    .is_some_and(|ui| ui.library_tabs.is_some())
            })
            .count()
    }

    /// The core's settings event with these tabs (another PC's copy taken).
    fn arrive(&self, defs: Vec<LibraryTabDef>) {
        let settings = {
            let mut saved = self.saved.lock();
            saved.ui.library_tabs = Some(defs);
            saved.clone()
        };
        receive_settings(settings);
    }
}

fn restore() {
    tabs::restore_library_tabs(&[], RestoreLibraryTabsOptions::default());
}

/// `vi.runAllTimersAsync()`: past the longest pause of the module.
async fn run_all_timers() {
    advance(2_000).await;
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// `newTabDef({}, id)`.
fn plain(id: &str) -> LibraryTabDef {
    new_tab_def(NewTabDefOptions::default(), Some(id))
}

fn sorted(sort: LibrarySortId, id: &str) -> LibraryTabDef {
    new_tab_def(
        NewTabDefOptions {
            sort: Some(sort),
            ..Default::default()
        },
        Some(id),
    )
}

fn filtered(filters: LibraryTabFilters, id: &str) -> LibraryTabDef {
    new_tab_def(
        NewTabDefOptions {
            filters: Some(filters),
            ..Default::default()
        },
        Some(id),
    )
}

fn on_tags(tags: &[&str]) -> LibraryTabFilters {
    LibraryTabFilters {
        tags: strings(tags),
        ..Default::default()
    }
}

fn pick_tags(tags: &[&str]) {
    tabs::update_active_tab(LibraryFiltersPatch {
        tags: Some(strings(tags)),
        ..Default::default()
    });
}

fn settings_tabs() -> Vec<LibraryTabDef> {
    SETTINGS_STORE
        .with(|s| s.settings.clone())
        .expect("settings")
        .ui
        .library_tabs
        .clone()
        .expect("tabs")
}

fn settings_tab(id: &str) -> LibraryTabDef {
    settings_tabs()
        .into_iter()
        .find(|d| d.id == id)
        .expect("the tab")
}

fn tab_ids() -> Vec<String> {
    settings_tabs().into_iter().map(|d| d.id).collect()
}

fn view() -> LibraryFilters {
    UI_STORE.with(|s| s.library.clone())
}

fn focus_request() -> Option<String> {
    UI_STORE.with(|s| s.library_focus_request.as_ref().map(|r| r.game_id.clone()))
}

fn focused_on(tab: &str) -> Option<String> {
    UI_STORE.with(|s| s.library_focus.get(tab).cloned())
}

fn at(game_id: &str, offset: f64) -> LibraryScrollPosition {
    LibraryScrollPosition {
        game_id: game_id.to_string(),
        offset,
    }
}

fn positions(list: &[(&str, &str)]) -> IndexMap<String, String> {
    list.iter()
        .map(|(tab, game)| (tab.to_string(), game.to_string()))
        .collect()
}

fn scrolls(list: &[(&str, &str, f64)]) -> IndexMap<String, LibraryScrollPosition> {
    list.iter()
        .map(|(tab, game, offset)| (tab.to_string(), at(game, *offset)))
        .collect()
}

fn legacy(id: &str, label: &str) -> LibraryTab {
    LibraryTab {
        id: id.to_string(),
        label: label.to_string(),
        ..Default::default()
    }
}

fn developer(name: &str) -> TabChoice {
    TabChoice::Developer {
        name: name.to_string(),
    }
}

fn publisher(name: &str) -> TabChoice {
    TabChoice::Publisher {
        name: name.to_string(),
    }
}

fn genre(id: &str) -> TabChoice {
    TabChoice::Genre { id: id.to_string() }
}

fn toggle(choice: TabChoice, game_id: &str) {
    tabs::toggle_tab_choice(&choice, game_id, None);
}

/// Whether the current tab has the choice.
fn has(choice: TabChoice) -> bool {
    has_tab_choice(
        tabs::current_tab_filters(&view(), &settings_tabs()).as_ref(),
        &choice,
    )
}

// describe('restoreLibraryTabs')

#[test]
fn makes_the_tabs_from_the_old_platform_tabs_on_the_first_run_and_shows_the_first() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_settings(|ui| {
            ui.library_tabs = None;
            ui.library_tab = String::new();
        });
        tabs::restore_library_tabs(
            &[
                legacy(LIBRARY_SETTINGS_TAB, "Settings"),
                legacy(LIBRARY_ALL_TAB, "All Games"),
                legacy("snes", "SNES"),
            ],
            RestoreLibraryTabsOptions::default(),
        );
        assert_eq!(tab_ids(), [LIBRARY_ALL_TAB, "snes"]);
        assert_eq!(view().tab, LIBRARY_ALL_TAB);
    });
}

#[test]
fn shows_the_tab_of_the_last_session_with_its_filters_sort_search_and_card() {
    ui_test(async {
        let set_up = SetUp::new();
        let def = LibraryTabDef {
            sort: LibrarySortId::Recent,
            query: Some("zelda".to_string()),
            ..filtered(on_tags(&["rpg"]), "rpg")
        };
        set_up.set_settings(|ui| {
            ui.library_tabs = Some(vec![plain(LIBRARY_ALL_TAB), def]);
            ui.library_tab = "rpg".to_string();
            ui.library_positions = positions(&[("rpg", "game-1")]);
        });
        restore();
        let view = view();
        assert_eq!(view.tab, "rpg");
        assert_eq!(view.tags, ["rpg"]);
        assert_eq!(view.sort, LibrarySortId::Recent);
        assert_eq!(view.query, "zelda");
        assert_eq!(focused_on("rpg").as_deref(), Some("game-1"));
    });
}

// PORT-NOTE: a `LibraryTabDef` cannot hold the old shapes: the saved JSON is read with migrate_saved_tab_def, as the
// core's settings file is, before it reaches the store.
#[test]
fn turns_tabs_saved_on_playable_first_into_recently_played_with_playable_first_and_saves_them() {
    ui_test(async {
        let set_up = SetUp::new();
        let mut old = serde_json::to_value(plain("a")).expect("json");
        old["sort"] = json!("playable");
        let mut before = serde_json::to_value(sorted(LibrarySortId::Size, "b")).expect("json");
        before
            .as_object_mut()
            .expect("an object")
            .remove("playableFirst");
        let defs = [old, before]
            .iter()
            .map(|def| migrate_saved_tab_def(def).expect("a tab"))
            .collect();
        set_up.set_tabs(defs, "a");
        restore();
        assert_eq!(view().sort, LibrarySortId::Recent);
        assert!(view().playable_first);
        run_all_timers().await;
        let saved: Vec<_> = set_up
            .saved_tabs()
            .iter()
            .map(|d| (d.sort, d.playable_first))
            .collect();
        assert_eq!(
            saved,
            [(LibrarySortId::Recent, true), (LibrarySortId::Size, true)]
        );
    });
}

#[test]
fn falls_back_to_the_first_tab_when_the_saved_one_is_gone() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_tabs(vec![plain("a")], "gone");
        restore();
        assert_eq!(view().tab, "a");
    });
}

#[test]
fn starts_on_the_settings_tab_when_playout_was_left_there() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_tabs(vec![plain("a")], LIBRARY_SETTINGS_TAB);
        restore();
        assert_eq!(view().tab, LIBRARY_SETTINGS_TAB);
    });
}

#[test]
fn marks_the_library_ready_only_once_the_last_tab_is_active() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_tabs(vec![plain("a"), plain("b")], "b");
        assert!(!UI_STORE.with(|s| s.library_ready));
        let seen: Rc<RefCell<Vec<(bool, String)>>> = Rc::default();
        let stop = UI_STORE.subscribe({
            let seen = seen.clone();
            move |s, _| {
                seen.borrow_mut()
                    .push((s.library_ready, s.library.tab.clone()));
            }
        });
        restore();
        stop();
        // Never ready on another tab: the first ready state already shows the saved one.
        let first_ready = seen.borrow().iter().find(|(ready, _)| *ready).cloned();
        assert_eq!(first_ready, Some((true, "b".to_string())));
        assert!(UI_STORE.with(|s| s.library_ready));
    });
}

#[test]
fn marks_the_library_ready_even_when_the_restore_fails_so_the_start_up_spinner_never_stays() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_tabs(vec![plain("a")], "a");
        let thrown = Rc::new(Cell::new(false));
        let stop = UI_STORE.subscribe({
            let thrown = thrown.clone();
            move |_, _| {
                if !thrown.replace(true) {
                    panic!("boom");
                }
            }
        });
        let failed = catch_unwind(AssertUnwindSafe(restore)).expect_err("the restore panics");
        assert_eq!(failed.downcast_ref::<&str>(), Some(&"boom"));
        stop();
        assert!(UI_STORE.with(|s| s.library_ready));
    });
}

#[test]
fn is_not_ready_before_the_settings_are_loaded() {
    ui_test(async {
        let _set_up = SetUp::new();
        SETTINGS_STORE.set_state(|s| {
            s.settings = None;
            s.loaded = false;
        });
        restore();
        assert!(!UI_STORE.with(|s| s.library_ready));
    });
}

// describe('changing the shown tab')

#[test]
fn keeps_its_filters_sort_and_search_saved_once_after_a_burst() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        pick_tags(&["rpg"]);
        tabs::update_active_tab(LibraryFiltersPatch {
            sort: Some(LibrarySortId::TitleAsc),
            ..Default::default()
        });
        tabs::update_active_tab(LibraryFiltersPatch {
            query: Some("mario".to_string()),
            ..Default::default()
        });
        assert_eq!(settings_tabs()[0].filters.tags, ["rpg"]);
        // PORT-NOTE: the calls are made by tasks here, so they get their turn before the count.
        settle().await;
        assert_eq!(set_up.tab_writes(), 0);
        run_all_timers().await;
        assert_eq!(set_up.tab_writes(), 1);
        let a = set_up.saved_tabs()[0].clone();
        assert_eq!(a.filters.tags, ["rpg"]);
        assert_eq!(a.sort, LibrarySortId::TitleAsc);
        assert_eq!(a.query.as_deref(), Some("mario"));
        // The other tab is untouched; switching shows its own view.
        tabs::activate_tab("b");
        assert!(view().genres.is_empty());
        assert_eq!(view().query, "");
        tabs::activate_tab("a");
        assert_eq!(view().query, "mario");
    });
}

#[test]
fn does_not_lose_a_pending_change_to_a_save_already_on_its_way() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        pick_tags(&["rpg"]);
        // Another write (the shown tab) answers with the tabs as saved before the change.
        tabs::activate_tab("b");
        tabs::activate_tab("a");
        settle().await;
        assert_eq!(settings_tabs()[0].filters.tags, ["rpg"]);
        run_all_timers().await;
        assert_eq!(set_up.saved_tabs()[0].filters.tags, ["rpg"]);
    });
}

#[test]
fn keeps_the_playable_first_button_with_the_tab_the_sort_and_filters_as_they_are() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        tabs::update_active_tab(LibraryFiltersPatch {
            sort: Some(LibrarySortId::Size),
            tags: Some(strings(&["rpg"])),
            ..Default::default()
        });
        tabs::update_active_tab(LibraryFiltersPatch {
            playable_first: Some(false),
            ..Default::default()
        });
        let shown = view();
        assert!(!shown.playable_first);
        assert_eq!(shown.sort, LibrarySortId::Size);
        assert_eq!(shown.tags, ["rpg"]);
        run_all_timers().await;
        let a = set_up.saved_tabs()[0].clone();
        assert!(!a.playable_first);
        assert_eq!(a.sort, LibrarySortId::Size);
        tabs::activate_tab("b");
        assert!(view().playable_first);
        tabs::activate_tab("a");
        assert!(!view().playable_first);
    });
}

#[test]
fn remembers_the_shown_tab_for_the_next_session() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        tabs::activate_tab("b");
        run_all_timers().await;
        assert_eq!(set_up.saved_ui().library_tab, "b");
    });
}

#[test]
fn saves_each_tab_position_once_the_focus_rests() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        tabs::remember_position("a", "g1");
        tabs::remember_position("a", "g2");
        settle().await;
        assert!(set_up.saved_ui().library_positions.is_empty());
        run_all_timers().await;
        assert_eq!(
            set_up.saved_ui().library_positions,
            positions(&[("a", "g2")])
        );
    });
}

// describe('adding and deleting tabs')

#[test]
fn adds_all_games_on_title_a_z_with_playable_first_at_the_end_and_shows_it() {
    ui_test(async {
        let _set_up = SetUp::with_a_and_b();
        let def = tabs::add_tab(None, None).expect("the new tab");
        assert_eq!(tab_ids().last(), Some(&def.id));
        assert_eq!(def.sort, LibrarySortId::TitleAsc);
        assert!(def.playable_first);
        assert_eq!(view().tab, def.id);
        assert!(view().playable_first);
    });
}

#[test]
fn deletes_the_shown_tab_and_shows_its_neighbour_the_last_tab_stays() {
    ui_test(async {
        let _set_up = SetUp::with_a_and_b();
        assert!(tabs::delete_tab("a"));
        assert_eq!(tab_ids(), ["b"]);
        assert_eq!(view().tab, "b");
        assert!(!tabs::delete_tab("b"));
        assert_eq!(tab_ids(), ["b"]);
    });
}

#[test]
fn reloads_the_shown_tab_when_settings_changes_its_filters() {
    ui_test(async {
        let _set_up = SetUp::with_a_and_b();
        let mut defs = settings_tabs();
        defs[0].filters.stores = strings(&["epic"]);
        tabs::set_tabs(&defs);
        assert_eq!(view().stores, ["epic"]);
    });
}

// describe('showChoiceInLibrary')

#[test]
fn reuses_a_tab_with_exactly_those_filters_else_adds_one_and_clears_its_search() {
    ui_test(async {
        let set_up = SetUp::new();
        let rpg = LibraryTabDef {
            query: Some("old".to_string()),
            ..filtered(on_tags(&["rpg"]), "rpg")
        };
        set_up.set_tabs(vec![plain("a"), rpg], "a");
        restore();
        tabs::show_choice_in_library(&on_tags(&["rpg"]), "g1");
        assert_eq!(view().tab, "rpg");
        assert_eq!(view().query, "");
        assert_eq!(settings_tabs().len(), 2);
        tabs::show_choice_in_library(&on_tags(&["roguelike"]), "g2");
        assert_eq!(settings_tabs().len(), 3);
        assert_eq!(view().tags, ["roguelike"]);
    });
}

// describe('review fixes')

#[test]
fn adds_a_tab_from_settings_without_leaving_the_shown_tab() {
    ui_test(async {
        let _set_up = SetUp::with_a_and_b();
        tabs::activate_tab(LIBRARY_SETTINGS_TAB);
        let def = tabs::add_tab(None, Some(AddTabOptions { show: Some(false) })).expect("a tab");
        assert_eq!(tab_ids().last(), Some(&def.id));
        assert_eq!(view().tab, LIBRARY_SETTINGS_TAB);
    });
}

#[test]
fn never_overwrites_a_tab_when_a_chip_is_pressed_with_every_tab_slot_used() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        let full: Vec<LibraryTabDef> = (0..40)
            .map(|i| {
                let filters = LibraryTabFilters {
                    genres: vec![format!("G{i}")],
                    ..Default::default()
                };
                filtered(filters, &format!("tab{i}"))
            })
            .collect();
        set_up.set_tabs(full.clone(), "tab0");
        tabs::show_choice_in_library(&on_tags(&["rpg"]), "g1");
        assert_eq!(settings_tabs(), full);
        let text = UI_STORE.with(|s| s.toasts.last().map(|toast| toast.text.clone()));
        let text = text.expect("a toast");
        assert!(text.contains("Up to 40 tabs"), "{text}");
    });
}

#[test]
fn writes_a_pending_change_at_once_when_flushed() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        pick_tags(&["rpg"]);
        tabs::remember_position("a", "g9");
        tabs::flush_library_tabs();
        settle().await;
        assert_eq!(set_up.saved_tabs()[0].filters.tags, ["rpg"]);
        assert_eq!(
            set_up.saved_ui().library_positions,
            positions(&[("a", "g9")])
        );
    });
}

#[test]
fn skips_the_unload_save_only_once_a_park_goes_ahead_never_after_one_called_off() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        // 'window:parking' alone (a park the window's return called off): the next real unload still saves.
        tabs::remember_position("a", "g4");
        tabs::flush_on_unload();
        settle().await;
        assert_eq!(
            set_up.saved_ui().library_positions,
            positions(&[("a", "g4")])
        );
        // 'window:unloading': saved then, and the unload that follows writes nothing more.
        tabs::remember_position("a", "g5");
        tabs::on_window_unloading();
        settle().await;
        assert_eq!(
            set_up.saved_ui().library_positions,
            positions(&[("a", "g5")])
        );
        let writes = set_up.api.update_settings.count();
        tabs::remember_position("a", "g6");
        tabs::flush_on_unload();
        settle().await;
        assert_eq!(set_up.api.update_settings.count(), writes);
    });
}

/// The part of `entry::Root` that ends with its window.
fn closing_root() -> Element {
    use_unmount(tabs::flush_on_unload);
    VNode::empty()
}

// PORT-NOTE: not in the original, where the browser fired `beforeunload` for a window that closed.
#[test]
fn writes_what_waits_when_the_window_closes() {
    let kept: Rc<RefCell<Option<SetUp>>> = Rc::default();
    ui_test_with_root(closing_root, {
        let kept = kept.clone();
        async move {
            let set_up = SetUp::with_a_and_b();
            settle().await;
            pick_tags(&["rpg"]);
            tabs::remember_position("a", "g9");
            kept.replace(Some(set_up));
        }
    });
    let set_up = kept.take().expect("the test ran");
    assert_eq!(set_up.saved_tabs()[0].filters.tags, ["rpg"]);
    assert_eq!(
        set_up.saved_ui().library_positions,
        positions(&[("a", "g9")])
    );
}

#[test]
fn keeps_each_tabs_scroll_in_the_view_at_once_and_saves_it_once_scrolling_rests() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        tabs::remember_scroll("a", Some(at("g12", 80.4)));
        tabs::remember_scroll("b", Some(at("g3", 10.0)));
        assert_eq!(
            UI_STORE.with(|s| s.library_scroll.get("a").cloned()),
            Some(at("g12", 80.4))
        );
        run_all_timers().await;
        assert_eq!(
            set_up.saved_ui().library_scroll,
            scrolls(&[("a", "g12", 80.0), ("b", "g3", 10.0)])
        );
        // Back at the top: nothing to remember for that tab.
        tabs::remember_scroll("a", None);
        tabs::flush_library_tabs();
        settle().await;
        assert_eq!(
            set_up.saved_ui().library_scroll,
            scrolls(&[("b", "g3", 10.0)])
        );
    });
}

#[test]
fn leaves_out_a_position_whose_game_id_is_too_long_to_save() {
    ui_test(async {
        let set_up = SetUp::with_a_and_b();
        tabs::remember_position("b", &format!("manual:{}", "x".repeat(400)));
        tabs::remember_position("a", "g1");
        run_all_timers().await;
        assert_eq!(
            set_up.saved_ui().library_positions,
            positions(&[("a", "g1")])
        );
    });
}

// describe('before and without saving')

#[test]
fn changes_no_tab_before_the_tabs_were_restored() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_tabs(vec![plain("a")], "a");
        assert_eq!(tabs::add_tab(None, None), None);
        tabs::set_tabs(&[]);
        tabs::show_choice_in_library(&on_tags(&["rpg"]), "g1");
        assert_eq!(tab_ids(), ["a"]);
        settle().await;
        assert_eq!(set_up.api.update_settings.count(), 0);
    });
}

#[test]
fn keeps_the_tabs_in_memory_only_when_settings_failed_to_load() {
    ui_test(async {
        let set_up = SetUp::new();
        set_up.set_settings(|ui| ui.library_tabs = None);
        tabs::restore_library_tabs(
            &[legacy(LIBRARY_ALL_TAB, "All Games")],
            RestoreLibraryTabsOptions { save: Some(false) },
        );
        tabs::add_tab(None, None);
        pick_tags(&["rpg"]);
        tabs::remember_position(LIBRARY_ALL_TAB, "g1");
        tabs::flush_library_tabs();
        run_all_timers().await;
        assert_eq!(settings_tabs().len(), 2);
        assert_eq!(set_up.api.update_settings.count(), 0);
    });
}

// describe('toggleTabChoice (a game page developer / publisher button, genre / tag chip)')

#[test]
fn adds_the_developer_to_the_shown_tab_keeps_its_other_filters_and_saves_it_with_the_tab() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::activate_tab("a");
        toggle(developer("FromSoftware"), "g1");
        let shown = view();
        assert_eq!(shown.tab, "a");
        assert_eq!(shown.developers, ["FromSoftware"]);
        assert_eq!(shown.tags, ["rpg"]);
        assert_eq!(shown.stores, ["steam"]);
        assert_eq!(focus_request().as_deref(), Some("g1"));
        run_all_timers().await;
        let a = settings_tab("a");
        assert_eq!(a.filters.developers, Some(strings(&["FromSoftware"])));
        assert_eq!(a.filters.tags, ["rpg"]);
        // A tab without a developer has none saved (the key left out, as an older PlayOut has it).
        assert_eq!(settings_tab("b").filters.developers, None);
        // Another tab shown: the view has none, not the developer of the tab shown before.
        tabs::activate_tab("b");
        assert!(view().developers.is_empty());
        // Taken off again: the saved tab has no empty list.
        toggle(developer("FromSoftware"), "g1");
        toggle(developer("FromSoftware"), "g1");
        run_all_timers().await;
        assert_eq!(settings_tab("b").filters.developers, None);
    });
}

#[test]
fn asks_for_the_games_card_only_when_the_tab_now_shows_it() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::activate_tab("a");
        UI_STORE.set_state(|s| {
            s.library_focus_request = None;
            s.library_focus = Shared::new(positions(&[("a", "g0")]));
        });
        let seen: RefCell<Vec<Vec<String>>> = RefCell::default();
        // Not shown there (a hidden game with Show hidden off, a PC game's developer on a PS2 tab).
        tabs::toggle_tab_choice(
            &developer("Valve"),
            "g1",
            Some(&|view: &LibraryFilters| {
                seen.borrow_mut().push(view.developers.clone());
                false
            }),
        );
        // The shows check got the tab as it now stands.
        assert_eq!(*seen.borrow(), [strings(&["Valve"])]);
        assert_eq!(view().tab, "a");
        assert_eq!(view().developers, ["Valve"]);
        assert_eq!(focus_request(), None);
        assert_eq!(focused_on("a").as_deref(), Some("g0"));
        // Shown: the card is asked for.
        tabs::toggle_tab_choice(
            &publisher("Valve"),
            "g1",
            Some(&|_view: &LibraryFilters| true),
        );
        assert_eq!(focus_request().as_deref(), Some("g1"));
        assert_eq!(focused_on("a").as_deref(), Some("g1"));
    });
}

#[test]
fn combines_several_developers_publishers_and_genres_on_one_tab() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::activate_tab("a");
        toggle(developer("Atlus"), "g1");
        toggle(developer("Ryu Ga Gotoku Studio"), "g2");
        toggle(publisher("Sega"), "g2");
        toggle(genre("action"), "g2");
        let shown = view();
        assert_eq!(shown.developers, ["Atlus", "Ryu Ga Gotoku Studio"]);
        assert_eq!(shown.publishers, ["Sega"]);
        assert_eq!(shown.tags, ["rpg", "action"]);
        assert_eq!(shown.stores, ["steam"]);
        run_all_timers().await;
        let filters = settings_tab("a").filters;
        assert_eq!(
            filters.developers,
            Some(strings(&["Atlus", "Ryu Ga Gotoku Studio"]))
        );
        assert_eq!(filters.publishers, Some(strings(&["Sega"])));
        assert_eq!(filters.tags, ["rpg", "action"]);
        assert_eq!(filters.stores, ["steam"]);
    });
}

#[test]
fn removes_only_that_choice_when_it_is_pressed_again_names_in_any_case() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        toggle(publisher("Bandai Namco"), "g1");
        toggle(publisher("Sega"), "g1");
        assert_eq!(view().publishers, ["Bandai Namco", "Sega"]);
        assert!(has(publisher("bandai namco")));
        toggle(publisher("bandai namco"), "g1");
        assert_eq!(view().publishers, ["Sega"]);
        assert!(!has(publisher("Bandai Namco")));
        run_all_timers().await;
        assert_eq!(
            settings_tab("b").filters.publishers,
            Some(strings(&["Sega"]))
        );
    });
}

#[test]
fn adds_and_removes_a_genre_chip_on_the_current_tab_its_other_genres_kept() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::activate_tab("a");
        toggle(genre("strategy"), "g1");
        assert_eq!(view().tags, ["rpg", "strategy"]);
        assert!(has(genre("strategy")));
        toggle(genre("rpg"), "g1");
        assert_eq!(view().tags, ["strategy"]);
        // No new tab: the shown one changed.
        assert_eq!(tab_ids(), ["a", "b"]);
    });
}

#[test]
fn keeps_the_filters_when_the_tab_is_shown_again_later() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        toggle(developer("Atlus"), "g1");
        tabs::activate_tab("a");
        assert!(view().developers.is_empty());
        tabs::activate_tab("b");
        assert_eq!(view().developers, ["Atlus"]);
    });
}

#[test]
fn uses_the_first_tab_while_the_settings_tab_is_shown_and_reads_its_choices_there() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::activate_tab(LIBRARY_SETTINGS_TAB);
        assert!(has(genre("rpg")));
        toggle(developer("Atlus"), "g1");
        assert_eq!(view().tab, "a");
        assert_eq!(view().developers, ["Atlus"]);
        assert_eq!(view().tags, ["rpg"]);
    });
}

#[test]
fn does_nothing_before_the_tabs_were_restored() {
    ui_test(async {
        let _set_up = SetUp::with_filters_on_a();
        tabs::reset_library_tabs_for_tests();
        toggle(developer("Atlus"), "g1");
        assert!(view().developers.is_empty());
    });
}

// describe('tabs saved with one developer / publisher (before 0.9.42)')

// PORT-NOTE: read with migrate_saved_tab_def, as the older sort above.
#[test]
fn loads_them_as_lists_of_one_shows_them_and_saves_them_migrated() {
    ui_test(async {
        let set_up = SetUp::new();
        let mut old = serde_json::to_value(plain("ea")).expect("json");
        let filters = old["filters"].as_object_mut().expect("the filters");
        filters.remove("developers");
        filters.remove("publishers");
        filters.insert("developer".to_string(), json!("EA Redwood Shores"));
        filters.insert("publisher".to_string(), json!(""));
        set_up.set_tabs(vec![migrate_saved_tab_def(&old).expect("a tab")], "ea");
        restore();
        assert_eq!(view().developers, ["EA Redwood Shores"]);
        assert!(view().publishers.is_empty());
        run_all_timers().await;
        let saved = serde_json::to_value(&set_up.saved_tabs()[0].filters).expect("json");
        assert_eq!(saved["developers"], json!(["EA Redwood Shores"]));
        assert_eq!(saved.get("developer"), None);
        assert_eq!(saved.get("publisher"), None);
    });
}

// describe("another PC's tabs (the Library tabs sync)")

fn with_a_search_on_b() -> SetUp {
    let set_up = SetUp::new();
    let b = LibraryTabDef {
        query: Some("mario".to_string()),
        ..plain("b")
    };
    set_up.set_tabs(vec![plain("a"), b], "b");
    restore();
    set_up
}

#[test]
fn keeps_the_shown_tab_and_shows_its_new_filters_and_sort_keeping_its_search_without_saving() {
    ui_test(async {
        let set_up = with_a_search_on_b();
        settle().await;
        let writes = set_up.tab_writes();
        let filters = LibraryTabFilters {
            platforms: strings(&["only-on-the-other-pc"]),
            ..Default::default()
        };
        set_up.arrive(vec![
            plain("c"),
            plain("a"),
            LibraryTabDef {
                sort: LibrarySortId::Recent,
                query: Some("mario".to_string()),
                ..filtered(filters, "b")
            },
        ]);
        let shown = view();
        assert_eq!(shown.tab, "b");
        assert_eq!(shown.platforms, ["only-on-the-other-pc"]);
        assert_eq!(shown.sort, LibrarySortId::Recent);
        assert_eq!(shown.query, "mario");
        run_all_timers().await;
        assert_eq!(set_up.tab_writes(), writes);
    });
}

#[test]
fn shows_the_neighbour_when_the_shown_tab_was_deleted_there_else_the_first() {
    ui_test(async {
        let set_up = with_a_search_on_b();
        set_up.arrive(vec![plain("a"), sorted(LibrarySortId::Size, "z")]);
        assert_eq!(view().tab, "a");
        tabs::activate_tab("z");
        set_up.arrive(vec![sorted(LibrarySortId::Added, "q")]);
        assert_eq!(view().tab, "q");
        assert_eq!(view().sort, LibrarySortId::Added);
    });
}

#[test]
fn leaves_the_view_alone_for_its_own_tabs_coming_back_and_while_its_own_change_waits() {
    ui_test(async {
        let set_up = with_a_search_on_b();
        pick_tags(&["rpg"]);
        set_up.arrive(vec![plain("a"), sorted(LibrarySortId::Size, "b")]);
        // The pending change is newer: it stays shown and is saved.
        assert_eq!(view().tags, ["rpg"]);
        run_all_timers().await;
        assert_eq!(set_up.saved_tabs()[1].filters.tags, ["rpg"]);
        // Its own save coming back changes nothing shown.
        set_up.arrive(set_up.saved_tabs());
        assert_eq!(view().tags, ["rpg"]);
    });
}
