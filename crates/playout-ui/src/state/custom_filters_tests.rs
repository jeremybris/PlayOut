//! The port of customFilters.test.ts.

use std::sync::Arc;

use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{CustomFilter, Game, LibraryTabFilters, Settings};
use serde_json::json;

use super::custom_filters::{
    confirm_delete_custom_filter, create_custom_filter, delete_custom_filter, edit_custom_filter,
    game_in_filter, toggle_game_in_filter, EditCustomFilterOptions,
};
use super::install_queue_tests::api::TestApi;
use super::install_queue_tests::game;
use super::library::LIBRARY_STORE;
use super::library_shown::library_shows_game;
use super::library_tabs::{
    self, activate_tab, restore_library_tabs, update_active_tab, RestoreLibraryTabsOptions,
};
use super::settings::SETTINGS_STORE;
use super::ui::{LibraryFiltersPatch, Modal, UI_STORE};
use crate::lib::library_tabs::{new_tab_def, NewTabDefOptions};
use crate::store::Shared;
use crate::testing::{advance, ui_test};

/// The settings API answers with the patch merged into what it last saved (the core's role).
struct SetUp {
    api: Arc<TestApi>,
    saved: Arc<Mutex<Settings>>,
}

impl SetUp {
    fn new(custom_filters: Vec<CustomFilter>) -> Self {
        let api = TestApi::provide();
        library_tabs::init();
        let mut settings = default_settings();
        settings.library.custom_filters = custom_filters;
        settings.ui.library_tabs = Some(vec![
            new_tab_def(NewTabDefOptions::default(), Some("a")),
            new_tab_def(
                NewTabDefOptions {
                    filters: Some(LibraryTabFilters {
                        custom: Some(ids(&["cf2"])),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                Some("b"),
            ),
        ]);
        settings.ui.library_tab = "a".to_string();
        let saved = Arc::new(Mutex::new(settings.clone()));
        api.update_settings.always({
            let saved = saved.clone();
            move |patch| {
                let mut saved = saved.lock();
                patch.apply_to(&mut saved);
                Ok(saved.clone())
            }
        });
        SETTINGS_STORE.set_state(|s| {
            s.settings = Some(Shared::new(settings));
            s.loaded = true;
        });
        let games = vec![
            game("steam:1", "Hades", json!({})),
            game("steam:2", "Celeste", json!({})),
        ];
        let by_id: IndexMap<String, Game> =
            games.iter().map(|g| (g.id.clone(), g.clone())).collect();
        LIBRARY_STORE.set_state(|s| {
            s.games = Shared::new(games);
            s.by_id = Shared::new(by_id);
        });
        restore_library_tabs(&[], RestoreLibraryTabsOptions { save: None });
        Self { api, saved }
    }

    fn saved(&self) -> Settings {
        self.saved.lock().clone()
    }

    fn saved_filters(&self) -> Vec<CustomFilter> {
        self.saved().library.custom_filters
    }

    /// The Filters > Custom of a saved tab.
    fn saved_custom(&self, index: usize) -> Option<Vec<String>> {
        let tabs = self.saved().ui.library_tabs.expect("the tabs");
        tabs[index].filters.custom.clone()
    }
}

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| id.to_string()).collect()
}

fn filter(id: &str, name: &str, icon: &str, game_ids: &[&str]) -> CustomFilter {
    CustomFilter {
        id: id.to_string(),
        name: name.to_string(),
        icon: icon.to_string(),
        game_ids: ids(game_ids),
        game_keys: None,
    }
}

fn hard_and_cozy() -> Vec<CustomFilter> {
    vec![
        filter("cf1", "Hard", "skull", &[]),
        filter("cf2", "Cozy", "leaf", &["steam:1"]),
    ]
}

/// The first of the filters as they stand.
fn first_filter() -> CustomFilter {
    super::custom_filters::custom_filters_now()[0].clone()
}

fn last_toast() -> Option<String> {
    UI_STORE.with(|s| s.toasts.last().map(|toast| toast.text.clone()))
}

fn view_custom() -> Vec<String> {
    UI_STORE.with(|s| s.library.custom.clone())
}

fn pick_custom(custom: &[&str]) {
    update_active_tab(LibraryFiltersPatch {
        custom: Some(ids(custom)),
        ..Default::default()
    });
}

/// `vi.runAllTimersAsync()`.
async fn run_all_timers() {
    advance(10_000).await;
}

// describe('createCustomFilter')

#[test]
fn saves_the_filter_with_the_game_in_it_and_confirms_with_a_toast() {
    ui_test(async {
        let set_up = SetUp::new(Vec::new());
        let made = create_custom_filter("  Couch   co-op ", "users", Some("steam:1"))
            .await
            .expect("the filter");
        assert_eq!(made.name, "Couch co-op");
        assert_eq!(made.icon, "users");
        assert_eq!(made.game_ids, ["steam:1"]);
        assert_eq!(set_up.saved_filters(), [made]);
        assert_eq!(
            last_toast().as_deref(),
            Some("Created the filter Couch co-op with Hades in it")
        );
    });
}

#[test]
fn refuses_an_empty_name_or_one_another_filter_has_any_case() {
    ui_test(async {
        let set_up = SetUp::new(vec![filter("x", "Couch", "star", &[])]);
        let made = create_custom_filter("   ", "star", Some("steam:1")).await;
        assert_eq!(made, None);
        assert_eq!(last_toast().as_deref(), Some("Give the filter a name."));
        let made = create_custom_filter("COUCH", "star", Some("steam:1")).await;
        assert_eq!(made, None);
        assert_eq!(
            last_toast().as_deref(),
            Some("You already have a filter with this name.")
        );
        assert_eq!(set_up.api.update_settings.count(), 0);
    });
}

#[test]
fn gives_an_unknown_icon_the_default_one() {
    ui_test(async {
        let _set_up = SetUp::new(Vec::new());
        let made = create_custom_filter("Mine", "not-an-icon", None).await;
        assert_eq!(made.expect("the filter").icon, "star");
    });
}

// describe('toggleGameInFilter (the options menu)')

#[test]
fn adds_the_game_then_removes_it() {
    ui_test(async {
        let set_up = SetUp::new(vec![filter("cf1", "Hard", "skull", &["steam:2"])]);
        assert!(!game_in_filter(&first_filter(), "steam:1"));
        assert!(toggle_game_in_filter("cf1", "steam:1").await);
        assert_eq!(set_up.saved_filters()[0].game_ids, ["steam:2", "steam:1"]);
        assert_eq!(last_toast().as_deref(), Some("Added Hades to Hard"));
        assert!(game_in_filter(&first_filter(), "steam:1"));
        assert!(toggle_game_in_filter("cf1", "steam:1").await);
        assert_eq!(set_up.saved_filters()[0].game_ids, ["steam:2"]);
        assert_eq!(last_toast().as_deref(), Some("Removed Hades from Hard"));
    });
}

// describe('editCustomFilter')

#[test]
fn renames_and_changes_the_icon_a_taken_name_is_refused() {
    ui_test(async {
        let set_up = SetUp::new(hard_and_cozy());
        let edit = |name: &str, icon: Option<&str>| EditCustomFilterOptions {
            name: Some(name.to_string()),
            icon: icon.map(str::to_string),
        };
        assert!(!edit_custom_filter("cf1", edit("cozy", None)).await);
        assert!(edit_custom_filter("cf1", edit("Brutal", Some("flame"))).await);
        assert_eq!(set_up.saved_filters()[0].name, "Brutal");
        assert_eq!(set_up.saved_filters()[0].icon, "flame");
        // Its own name again (another case) is fine.
        assert!(edit_custom_filter("cf1", edit("BRUTAL", None)).await);
        assert_eq!(set_up.saved_filters()[0].name, "BRUTAL");
    });
}

// describe('deleteCustomFilter')

#[test]
fn removes_it_from_settings_and_from_every_tab_that_had_it_picked_the_shown_one_too() {
    ui_test(async {
        let set_up = SetUp::new(hard_and_cozy());
        activate_tab("b");
        assert_eq!(view_custom(), ["cf2"]);
        assert!(delete_custom_filter("cf2").await);
        run_all_timers().await;
        let left: Vec<String> = set_up.saved_filters().into_iter().map(|f| f.id).collect();
        assert_eq!(left, ["cf1"]);
        assert!(view_custom().is_empty());
        // An emptied list is left out of the saved tab.
        assert_eq!(set_up.saved_custom(1), None);
        assert_eq!(last_toast().as_deref(), Some("Deleted the filter Cozy"));
    });
}

#[test]
fn saves_the_filter_and_the_tabs_that_picked_it_in_one_settings_write() {
    ui_test(async {
        let set_up = SetUp::new(hard_and_cozy());
        // A filter pick still waiting for its pause is folded into the same write.
        pick_custom(&["cf2", "cf1"]);
        // `updateSettings.mockClear()`: the calls so far do not count.
        let before = set_up.api.update_settings.count();
        assert!(delete_custom_filter("cf2").await);
        run_all_timers().await;
        let calls = set_up.api.update_settings.calls();
        assert_eq!(calls.len(), before + 1);
        let patch = &calls[before];
        let filters = patch
            .library
            .as_ref()
            .and_then(|library| library.custom_filters.as_ref())
            .expect("the filters");
        assert_eq!(filters.len(), 1);
        assert_eq!(filters[0].id, "cf1");
        let tabs = patch
            .ui
            .as_ref()
            .and_then(|ui| ui.library_tabs.clone().flatten())
            .expect("the tabs");
        let custom: Vec<Option<Vec<String>>> =
            tabs.into_iter().map(|tab| tab.filters.custom).collect();
        assert_eq!(custom, [Some(ids(&["cf1"])), None]);
        assert_eq!(view_custom(), ["cf1"]);
    });
}

#[test]
fn asks_first_naming_the_filter() {
    ui_test(async {
        let _set_up = SetUp::new(vec![filter("cf1", "Hard", "skull", &["a", "b"])]);
        confirm_delete_custom_filter("cf1");
        let state = UI_STORE.get_state();
        let Some(Modal::Confirm { title, danger, .. }) = state.modals.last().map(|m| &m.modal)
        else {
            panic!("no confirm dialog");
        };
        assert_eq!(title, "Delete Hard?");
        assert_eq!(*danger, Some(true));
    });
}

// describe('libraryShowsGame with Filters > Custom')

#[test]
fn narrows_by_the_picked_filters_a_game_page_s_buttons_ask_it_before_focusing_a_card() {
    ui_test(async {
        let _set_up = SetUp::new(vec![filter("cf1", "Hard", "skull", &["steam:2"])]);
        let mut view = UI_STORE.get_state().library.clone();
        view.custom = ids(&["cf1"]);
        assert!(!library_shows_game("steam:1", &view));
        assert!(library_shows_game("steam:2", &view));
        view.custom = Vec::new();
        assert!(library_shows_game("steam:1", &view));
    });
}

// describe('Library tabs with Filters > Custom')

#[test]
fn saves_the_picked_filters_with_the_tab_and_loads_them_back_an_empty_list_is_left_out() {
    ui_test(async {
        let set_up = SetUp::new(vec![filter("cf1", "Hard", "skull", &[])]);
        pick_custom(&["cf1"]);
        run_all_timers().await;
        assert_eq!(set_up.saved_custom(0), Some(ids(&["cf1"])));
        activate_tab("b");
        assert_eq!(view_custom(), ["cf2"]);
        activate_tab("a");
        assert_eq!(view_custom(), ["cf1"]);
        pick_custom(&[]);
        run_all_timers().await;
        assert_eq!(set_up.saved_custom(0), None);
    });
}
