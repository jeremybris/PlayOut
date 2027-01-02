//! The port of CoverMenu.test.tsx: the options menu Y (or a right click) opens over a cover. Create a filter, and (once
//! the user has filters) Custom filters, whose list adds the game to a filter or removes it.
//!
//! The settings calls go to the in-memory API (api/mock), which merges a patch as the original's mocked client did.

use std::rc::Rc;

use dioxus::prelude::*;
use indexmap::IndexMap;
use playout_shared::types::{CustomFilter, Game, RemoteLibrary, SettingsPatch};
use serde_json::{json, Value};

use std::cell::RefCell;

use super::console_icon_tests::page::{page_test, El, Page};
use super::cover_menu::{neighbour_of, recomp_folder, CoverMenuHost, TEST_CARD_KEYS};
use crate::api::client::api;
use crate::api::mock::{create_mock_api, MockOptions};
use crate::api_ctx::provide_api;
use crate::input::actions::{pop_layer, push_layer};
use crate::input::focus::{
    get_current_focus_key, init_focus, set_focus, use_focusable, UseFocusableConfig,
};
use crate::lib::popup_openers::register_card_focuser;
use crate::state::favorite::close_cover_menu;
use crate::state::library::LIBRARY_STORE;
use crate::state::settings::SETTINGS_STORE;
use crate::state::streaming::STREAMING_STORE;
use crate::state::ui::{CoverMenu, LibraryFiltersPatch, Modal, UI_STORE};
use crate::store::Shared;

fn hades(patch: Value) -> Game {
    let mut game = json!({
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
    });
    if let (Some(game), Value::Object(patch)) = (game.as_object_mut(), patch) {
        game.extend(patch);
    }
    serde_json::from_value(game).expect("a game")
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

fn open_menu(game_id: &str) {
    UI_STORE.set_cover_menu(Some(CoverMenu {
        game_id: game_id.to_string(),
        focus_key: format!("card:library:{game_id}"),
    }));
}

/// A window whose settings hold `custom_filters` and whose library holds Hades, with Hades' menu asked for. Nothing
/// is rendered yet.
async fn set_up(custom_filters: Vec<CustomFilter>) -> Page {
    let mut page = Page::new(|| rsx! { CoverMenuHost {} });
    page.run(|| {
        provide_api(create_mock_api(MockOptions {
            search: Some(String::new()),
        }));
        init_focus();
    });
    let patch: SettingsPatch =
        serde_json::from_value(json!({ "library": { "customFilters": custom_filters } }))
            .expect("a patch");
    page.render();
    let saved = page
        .ask(async move { api().update_settings(patch).await })
        .await
        .expect("the settings");
    page.run(|| {
        SETTINGS_STORE.set_state(|s| {
            s.settings = Some(Shared::new(saved));
            s.loaded = true;
        });
        let game = hades(json!({}));
        LIBRARY_STORE.set_state(|s| {
            s.games = Shared::new(vec![game.clone()]);
            s.by_id = Shared::new(IndexMap::from([(game.id.clone(), game)]));
        });
        open_menu("steam:1");
    });
    page
}

/// `saved.library.customFilters[index].gameIds`.
async fn saved_ids(page: &mut Page, index: usize) -> Vec<String> {
    let saved = page
        .ask(async { api().get_settings().await })
        .await
        .expect("the settings");
    saved.library.custom_filters[index].game_ids.clone()
}

fn rows(page: &Page) -> Vec<El> {
    page.host()
        .class("cover-menu")
        .map(|menu| menu.all(&|el| el.attr("role") == Some("menuitem")))
        .unwrap_or_default()
}

fn row(page: &Page, text: &str) -> Option<El> {
    rows(page).into_iter().find(|r| r.text().starts_with(text))
}

async fn click(page: &mut Page, text: &str) {
    let row = row(page, text);
    assert!(row.is_some(), "no row {text:?}");
    page.click(row).await;
}

fn menu_open(page: &Page) -> bool {
    page.run(|| UI_STORE.get_state().cover_menu.is_some())
}

#[test]
fn offers_create_a_filter_which_opens_its_dialog_for_this_game() {
    page_test(async {
        let mut page = set_up(Vec::new()).await;
        page.settle().await;
        assert!(row(&page, "Create a filter…").is_some());
        // No list without a filter.
        assert!(row(&page, "Custom filters").is_none());
        click(&mut page, "Create a filter…").await;
        assert!(!menu_open(&page));
        page.run(|| {
            let state = UI_STORE.get_state();
            assert!(matches!(
                state.modals.last().map(|entry| &entry.modal),
                Some(Modal::CustomFilter { game_id: Some(id), .. }) if id == "steam:1"
            ));
        });
    });
}

#[test]
fn adds_the_game_to_a_filter_and_removes_it_again_from_the_custom_filters_list() {
    page_test(async {
        let mut page = set_up(vec![
            filter("cf1", "Hard", "skull", &[]),
            filter("cf2", "Cozy", "leaf", &["steam:1"]),
        ])
        .await;
        page.settle().await;
        assert!(row(&page, "Custom filters")
            .expect("the row")
            .text()
            .contains("In 1"));
        click(&mut page, "Custom filters").await;
        let texts: Vec<String> = rows(&page).iter().map(El::text).collect();
        assert_eq!(texts, ["Add to Hard", "Remove from Cozy"]);
        assert!(rows(&page)[0]
            .first(|el| el.tag == "svg" && el.has_class("lucide-skull"))
            .is_some());
        click(&mut page, "Add to Hard").await;
        assert_eq!(saved_ids(&mut page, 0).await, ["steam:1"]);
        // The list stays open, the row now the other way round.
        assert!(row(&page, "Remove from Hard").is_some());
        click(&mut page, "Remove from Cozy").await;
        assert!(saved_ids(&mut page, 1).await.is_empty());
        assert!(row(&page, "Add to Cozy").is_some());
    });
}

#[test]
fn offers_create_a_filter_and_custom_filters_on_a_paired_hosts_game_too() {
    page_test(async {
        let hosted = hades(json!({
            "id": "remote:h1:9",
            "title": "Celeste",
            "sortTitle": "celeste",
            "installed": false,
            "remote": {
                "hostId": "h1",
                "hostName": "Den",
                "hostGameId": "9",
                "streamable": true,
                "downloadable": false
            }
        }));
        let mut page = set_up(vec![filter("cf1", "Hard", "skull", &[])]).await;
        page.run(|| {
            STREAMING_STORE.set_state(|s| {
                s.remote = Some(Shared::new(RemoteLibrary {
                    games: vec![hosted],
                    updated_at: "2026-11-01T00:00:00.000Z".to_string(),
                    ..Default::default()
                }));
            });
            open_menu("remote:h1:9");
        });
        page.settle().await;
        assert!(row(&page, "Details").is_some());
        assert!(row(&page, "Create a filter…").is_some());
        click(&mut page, "Custom filters").await;
        click(&mut page, "Add to Hard").await;
        // Read before the clock moves on: a toast leaves by itself.
        let toast = page.run(|| {
            UI_STORE
                .get_state()
                .toasts
                .last()
                .map(|toast| toast.text.clone())
        });
        assert_eq!(toast.as_deref(), Some("Added Celeste to Hard"));
        assert_eq!(saved_ids(&mut page, 0).await, ["remote:h1:9"]);
    });
}

/// PORT-NOTE: the original put two cards in the document. There is no document here, so the menu is given the keys the
/// page would have answered (TEST_CARD_KEYS); the query itself is not run. See notes/not-ported/ui_components_1.md.
#[test]
fn closes_and_focuses_the_next_card_when_the_game_leaves_the_library_view_it_is_narrowed_by() {
    page_test(async {
        let cards = ["card:library:steam:1", "card:library:steam:2"].map(str::to_string);
        assert_eq!(
            neighbour_of(&cards, "card:library:steam:1").as_deref(),
            Some("card:library:steam:2")
        );
        assert_eq!(
            neighbour_of(&cards, "card:library:steam:2").as_deref(),
            Some("card:library:steam:1")
        );
        assert_eq!(neighbour_of(&cards, "card:library:steam:3"), None);

        let mut page = set_up(vec![
            filter("cf1", "Hard", "skull", &["steam:1", "steam:2"]),
            filter("cf2", "Cozy", "leaf", &[]),
        ])
        .await;
        // The grid's card focuser (LibraryGrid registers it): the card focus goes to.
        let focused: Rc<RefCell<Vec<String>>> = Rc::default();
        let unregister = page.run(|| {
            // Two cards of the grid: this game's and the one after it.
            TEST_CARD_KEYS.set(Some(cards.to_vec()));
            UI_STORE.set_library_filters(LibraryFiltersPatch {
                custom: Some(vec!["cf1".to_string()]),
                ..Default::default()
            });
            let focused = focused.clone();
            register_card_focuser("library", move |id: &str| {
                focused.borrow_mut().push(id.to_string());
                true
            })
        });
        page.settle().await;
        click(&mut page, "Custom filters").await;
        // Adding it to Cozy (not picked) keeps the menu open.
        click(&mut page, "Add to Cozy").await;
        assert!(menu_open(&page));
        assert!(focused.borrow().is_empty());
        click(&mut page, "Remove from Hard").await;
        assert_eq!(saved_ids(&mut page, 0).await, ["steam:2"]);
        // Still in Cozy, but Cozy is not picked: the card leaves, the menu goes, focus to its neighbour.
        assert!(!menu_open(&page));
        assert_eq!(*focused.borrow(), ["steam:2"]);
        page.run(unregister);
    });
}

/// The library's card and a control of the window that a row of the menu opened.
#[component]
fn CardAndWindow() -> Element {
    for key in ["card:library:steam:1", "window:name"] {
        use_focusable(UseFocusableConfig {
            focus_key: Some(key.to_string()),
            ..Default::default()
        });
    }
    rsx! {}
}

/// PORT-NOTE: new (see `close_cover_menu`): with a window that opened meanwhile the focus stays in it.
#[test]
fn gives_the_focus_back_to_the_card_unless_a_window_opened_meanwhile() {
    page_test(async {
        let mut page = Page::new(|| rsx! { CardAndWindow {} });
        page.run(init_focus);
        page.render();
        page.settle().await;

        // Closed with nothing opened: the card.
        page.run(|| {
            open_menu("steam:1");
            push_layer("menu", None);
            set_focus("window:name");
            close_cover_menu(None);
            pop_layer("menu");
        });
        page.settle().await;
        assert_eq!(
            page.run(get_current_focus_key).as_deref(),
            Some("card:library:steam:1")
        );

        // A row that closes the menu and opens a window: the window keeps it.
        page.run(|| {
            open_menu("steam:1");
            push_layer("menu", None);
            close_cover_menu(None);
            pop_layer("menu");
            push_layer("window", None);
            set_focus("window:name");
        });
        page.settle().await;
        assert_eq!(
            page.run(get_current_focus_key).as_deref(),
            Some("window:name")
        );
    });
}

#[test]
fn show_in_folder_opens_the_recompilation_of_the_cards_own_copy_only() {
    let copy = |id: &str, patch: Value| {
        let mut all = json!({ "id": id, "source": "rom", "installed": false });
        if let (Some(all), Value::Object(patch)) = (all.as_object_mut(), patch) {
            all.extend(patch);
        }
        hades(all)
    };
    let recomp = copy(
        "rom:xbox360:ge",
        json!({ "platformId": "xbox360", "metadata": { "recomp": {
            "titleKey": "xbox360:ge", "count": 1, "installed": ["ger"], "preferred": "ger", "updatedAt": ""
        } } }),
    );
    let disc = copy(
        "rom:ps3:ge",
        json!({ "platformId": "ps3", "installed": true, "romPath": "C:\\roms\\ps3\\ge.chd" }),
    );
    let store = copy(
        "steam:1",
        json!({ "source": "steam", "platformId": "steam" }),
    );
    let of = |game: &Game, copies: &[&Game]| {
        let copies: Vec<Game> = copies.iter().map(|copy| (*copy).clone()).collect();
        recomp_folder(game, &copies)
    };
    // The PS3 disc has its own folder, whatever shares its card.
    assert_eq!(of(&disc, &[&recomp, &disc]), None);
    assert_eq!(of(&recomp, &[&recomp, &disc]).as_deref(), Some("ger"));
    // A store copy that is not installed has no folder but the recompilation's.
    assert_eq!(of(&store, &[&store, &recomp]).as_deref(), Some("ger"));
}
