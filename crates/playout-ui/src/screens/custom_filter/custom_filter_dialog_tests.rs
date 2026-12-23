//! The port of CustomFilterDialog.test.tsx.
//!
//! Create a filter (a game's options menu > Create a filter) and its edit form (Filters > Custom > Rename / Change
//! icon): a name and an icon are needed before Create works; the filter is saved with the game in it.
//!
//! The settings calls go to the in-memory API (api/mock), which merges a patch as the original's mocked client did.

mod page;

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::types::{CustomFilter, Game, PlayOutEventName, SettingsPatch};
use serde_json::json;

use self::page::{page_test, El, Page};
use super::custom_filter_dialog::{CustomFilterDialog, CustomFilterFocus};
use crate::api::client::api;
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx;
use crate::input::focus::init_focus;
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::{use_settings_store, SETTINGS_STORE};
use crate::state::ui::{ToastKind, UI_STORE};
use crate::store::Shared;

fn hades() -> Game {
    serde_json::from_value(json!({
        "id": "steam:1",
        "externalId": "1",
        "title": "Hades",
        "sortTitle": "hades",
        "source": "steam",
        "platformId": "steam",
        "installed": true,
        "hidden": false,
        "favorite": false,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "spawned" },
        "addedAt": "2026-11-01T00:00:00.000Z",
        "playtimeMinutes": 0,
        "playCount": 0,
        "metadataStatus": "done",
        "user": {},
        "media": {},
        "metadata": {}
    }))
    .expect("a game")
}

fn filter(id: &str, name: &str, icon: &str, game_ids: &[&str]) -> CustomFilter {
    CustomFilter {
        id: id.to_string(),
        name: name.to_string(),
        icon: icon.to_string(),
        game_ids: game_ids.iter().map(|id| id.to_string()).collect(),
        ..Default::default()
    }
}

/// The dialog open in a window of its own.
struct Opened {
    page: Page,
    /// How often `on_close` was called.
    closed: Rc<Cell<u32>>,
}

/// The dialog `dialog(on_close)` makes, in a window whose settings hold `custom_filters` and whose library holds Hades.
/// `search`: the mock API's flags.
async fn open(
    custom_filters: Vec<CustomFilter>,
    search: &str,
    dialog: fn(EventHandler<()>) -> Element,
) -> Opened {
    let closed = Rc::new(Cell::new(0));
    let mut page = Page::new({
        let closed = closed.clone();
        move || {
            let closed = closed.clone();
            let on_close = use_callback(move |_: ()| closed.set(closed.get() + 1));
            // The settings are there before the dialog is.
            let loaded = use_settings_store(|s| s.loaded);
            rsx! {
                if loaded {
                    {dialog(on_close)}
                }
            }
        }
    });
    page.run(|| {
        api_ctx::provide_api(create_mock_api(MockOptions {
            search: Some(search.to_string()),
        }));
        init_focus();
    });
    page.render();
    let patch: SettingsPatch =
        serde_json::from_value(json!({ "library": { "customFilters": custom_filters } }))
            .expect("a patch");
    let saved = page
        .ask(async move { api().update_settings(patch).await })
        .await
        .expect("the settings");
    page.run(|| {
        let game = hades();
        LIBRARY_STORE.set_state(|s| {
            s.games = Shared::new(vec![game.clone()]);
            s.by_id = Shared::new(IndexMap::from([(game.id.clone(), game)]));
        });
        SETTINGS_STORE.set_state(|s| {
            s.settings = Some(Shared::new(saved));
            s.loaded = true;
        });
    });
    page.settle().await;
    Opened { page, closed }
}

/// `<CustomFilterDialog gameId="steam:1" onClose={onClose} />`.
fn create_dialog(on_close: EventHandler<()>) -> Element {
    rsx! {
        CustomFilterDialog { game_id: "steam:1", on_close }
    }
}

/// `<CustomFilterDialog filterId="cf1" focus="icon" onClose={onClose} />`.
fn edit_dialog(on_close: EventHandler<()>) -> Element {
    rsx! {
        CustomFilterDialog { filter_id: "cf1", focus: CustomFilterFocus::Icon, on_close }
    }
}

async fn open_create(custom_filters: Vec<CustomFilter>) -> Opened {
    open(custom_filters, "", create_dialog).await
}

impl Opened {
    fn name_field(&self) -> Option<El> {
        self.page
            .host()
            .first(|el| el.tag == "input" && el.attr("aria-label") == Some("Name"))
    }

    fn name_value(&self) -> String {
        self.name_field()
            .expect("the name field")
            .attr("value")
            .unwrap_or_default()
            .to_string()
    }

    async fn type_name(&mut self, text: &str) {
        let field = self.name_field();
        self.page.input(field, text).await;
    }

    fn button(&self, text: &str) -> Option<El> {
        self.page
            .host()
            .first(|el| el.tag == "button" && el.text() == text)
    }

    async fn click_button(&mut self, text: &str) {
        let button = self.button(text);
        self.page.click(button).await;
    }

    fn tile(&self, label: &str) -> Option<El> {
        self.page
            .host()
            .first(|el| el.attr("role") == Some("radio") && el.attr("aria-label") == Some(label))
    }

    async fn click_tile(&mut self, label: &str) {
        let tile = self.tile(label);
        self.page.click(tile).await;
    }

    fn tile_checked(&self, label: &str) -> bool {
        self.tile(label).expect("the tile").attr("aria-checked") == Some("true")
    }

    fn create_off(&self) -> bool {
        let button = self.button("Create").expect("the Create button");
        button.attr("disabled").is_some() || button.attr("aria-disabled") == Some("true")
    }

    fn alert(&self) -> Option<String> {
        self.page
            .host()
            .first(|el| el.attr("role") == Some("alert"))
            .map(|el| el.text())
    }

    /// `saved.library.customFilters`.
    async fn saved(&mut self) -> Vec<CustomFilter> {
        self.page
            .ask(async { api().get_settings().await })
            .await
            .expect("the settings")
            .library
            .custom_filters
    }
}

// --- Create a filter ------------------------------------------------------------------------------------------------

#[test]
fn offers_the_forty_icons_each_in_its_own_colour() {
    page_test(async {
        let dialog = open_create(Vec::new()).await;
        let host = dialog.page.host();
        let tiles = host.all(&|el| el.attr("role") == Some("radio"));
        assert_eq!(tiles.len(), 40);
        let colours: HashSet<String> = tiles
            .iter()
            .map(|tile| {
                let svg = tile.first(|el| el.tag == "svg").expect("the icon");
                let style = svg.attr("style").expect("the icon's style").to_string();
                assert!(style.contains("color: #"), "{style}");
                style
            })
            .collect();
        assert_eq!(colours.len(), 40);
        assert!(host.text().contains("Hades goes in it"));
    });
}

#[test]
fn keeps_create_off_until_it_has_a_name_and_an_icon_then_saves_the_filter_with_the_game() {
    page_test(async {
        let mut dialog = open_create(Vec::new()).await;
        assert!(dialog.create_off());
        dialog.type_name("Rogue nights").await;
        assert!(dialog.create_off());
        dialog.click_tile("Skull").await;
        assert!(dialog.tile_checked("Skull"));
        assert!(!dialog.create_off());
        dialog.click_button("Create").await;
        let saved = dialog.saved().await;
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Rogue nights");
        assert_eq!(saved[0].icon, "skull");
        assert_eq!(saved[0].game_ids, ["steam:1"]);
        assert!(dialog.closed.get() > 0);
        let toast = dialog.page.run(|| {
            UI_STORE
                .get_state()
                .toasts
                .last()
                .map(|toast| toast.text.clone())
        });
        assert_eq!(
            toast.as_deref(),
            Some("Created the filter Rogue nights with Hades in it")
        );
    });
}

#[test]
fn says_when_the_name_is_taken_any_case_and_keeps_create_off() {
    page_test(async {
        let mut dialog = open_create(vec![filter("cf1", "Cozy", "leaf", &[])]).await;
        dialog.type_name("  cozy ").await;
        dialog.click_tile("Star").await;
        assert_eq!(
            dialog.alert().as_deref(),
            Some("You already have a filter with this name.")
        );
        assert!(dialog.create_off());
    });
}

#[test]
fn cuts_a_name_at_40_characters() {
    page_test(async {
        let mut dialog = open_create(Vec::new()).await;
        dialog.type_name(&"x".repeat(60)).await;
        assert_eq!(dialog.name_value().len(), 40);
    });
}

#[test]
fn does_not_let_leading_spaces_use_up_the_40_characters_the_counter_shows_what_the_field_holds() {
    page_test(async {
        let mut dialog = open_create(Vec::new()).await;
        dialog.type_name(&format!("   {}", "y".repeat(45))).await;
        assert_eq!(dialog.name_value(), "y".repeat(40));
        assert!(dialog.page.host().text().contains("40/40"));
    });
}

/// PORT-NOTE: the original held the save back by hand and counted the mocked `updateSettings` calls. Here the slow
/// mock API (`mock=slow`, 800 ms an answer) holds it back, and each saved patch is counted by its 'settings:changed'.
#[test]
fn saves_once_for_a_double_press_and_never_calls_its_own_new_name_taken_while_saving() {
    page_test(async {
        let mut dialog = open(Vec::new(), "?mock=slow", create_dialog).await;
        let saves = Rc::new(Cell::new(0));
        dialog.page.run(|| {
            let saves = saves.clone();
            // The Unsubscribe is dropped: it listens as long as the window lives.
            let _ = api_ctx::on(PlayOutEventName::SettingsChanged, move |_| {
                saves.set(saves.get() + 1);
            });
        });
        dialog.type_name("Rogue nights").await;
        dialog.click_tile("Skull").await;
        let create = dialog.button("Create").expect("the Create button");
        dialog.page.send_click(&create);
        dialog.page.send_click(&create);
        dialog.page.run_for(200).await;
        // Saving: the settings store already holds the new filter.
        assert_eq!(saves.get(), 0);
        let held = dialog.page.run(|| {
            SETTINGS_STORE
                .get_state()
                .settings
                .as_ref()
                .map(|settings| settings.library.custom_filters.len())
        });
        assert_eq!(held, Some(1));
        assert_eq!(dialog.alert(), None);
        dialog.page.settle().await;
        assert_eq!(saves.get(), 1);
        assert_eq!(dialog.saved().await.len(), 1);
        let errors = dialog.page.run(|| {
            UI_STORE
                .get_state()
                .toasts
                .iter()
                .filter(|toast| toast.kind == ToastKind::Error)
                .count()
        });
        assert_eq!(errors, 0);
        assert!(dialog.closed.get() > 0);
    });
}

// --- Edit a filter --------------------------------------------------------------------------------------------------

#[test]
fn starts_from_its_name_and_icon_and_saves_a_new_icon() {
    page_test(async {
        let mut dialog = open(
            vec![filter("cf1", "Cozy", "leaf", &["steam:1"])],
            "",
            edit_dialog,
        )
        .await;
        assert_eq!(dialog.name_value(), "Cozy");
        assert!(dialog.tile_checked("Leaf"));
        dialog.click_tile("Coffee").await;
        dialog.click_button("Save").await;
        assert_eq!(
            dialog.saved().await[0],
            filter("cf1", "Cozy", "coffee", &["steam:1"])
        );
    });
}
