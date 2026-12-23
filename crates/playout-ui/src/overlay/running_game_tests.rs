//! The port of runningGame.test.ts.

use std::sync::Arc;

use playout_shared::types::{Game, PlayOutEvent, PlayOutEventName};
use serde_json::{json, Value};

use super::overlay_store_tests::api::TestApi;
use super::running_game::{init, RUNNING_GAME_STORE};
use crate::page;
use crate::state::library::LIBRARY_STORE;
use crate::testing::{advance, settle, ui_test};

fn titled(id: &str, title: &str) -> Game {
    serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "pc",
        "title": title,
        "sortTitle": title,
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "addedAt": "2026-11-01T00:00:00.000Z",
        "playtimeMinutes": 0,
        "playCount": 0,
        "metadataStatus": "done",
        "metadata": {},
        "media": {},
        "user": {}
    }))
    .expect("a game")
}

/// The overlay's page (state/library must stay empty there), with both stores listening to main's events; get_game
/// answers a game titled as its id.
fn window() -> Arc<TestApi> {
    page::set_search("?overlay=1");
    let api = TestApi::provide();
    api.get_game.always(|id| Ok(Some(titled(id, id))));
    init();
    crate::state::library::init();
    api
}

/// `emit('library:changed', payload)`; main always sends a reason.
fn library_changed(api: &TestApi, mut payload: Value) {
    payload["reason"] = json!("scan");
    let event = PlayOutEvent::from_payload_json(PlayOutEventName::LibraryChanged, payload)
        .expect("a library:changed payload");
    api.emit(event);
}

fn many(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("g{i}")).collect()
}

fn shown() -> Option<Game> {
    RUNNING_GAME_STORE.with(|s| s.game.clone())
}

fn shown_title() -> Option<String> {
    shown().map(|game| game.title)
}

// --- running game store ---

#[test]
fn asks_for_the_running_game_alone_when_it_is_set() {
    ui_test(async {
        let api = window();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        settle().await;
        assert_eq!(api.get_game.calls(), ["a"]);
        assert_eq!(shown().map(|game| game.id).as_deref(), Some("a"));
        assert_eq!(api.get_library.count(), 0);
    });
}

#[test]
fn drops_the_game_when_the_game_ends() {
    ui_test(async {
        let _api = window();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        settle().await;
        assert!(shown().is_some());
        RUNNING_GAME_STORE.set_game_id(None);
        assert_eq!(shown(), None);
    });
}

#[test]
fn keeps_a_late_answer_for_an_older_game_out() {
    ui_test(async {
        let api = window();
        let answer_a = api.get_game.answer_later();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        // The first request is made before the second, as the original's synchronous call was.
        settle().await;
        RUNNING_GAME_STORE.set_game_id(Some("b"));
        settle().await;
        let _ = answer_a.send(Ok(Some(titled("a", "a"))));
        settle().await;
        assert_eq!(api.get_game.calls(), ["a", "b"]);
        assert_eq!(shown().map(|game| game.id).as_deref(), Some("b"));
    });
}

#[test]
fn asks_again_on_a_library_changed_naming_the_running_game_or_naming_none() {
    ui_test(async {
        let api = window();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        settle().await;
        api.get_game.always(|id| Ok(Some(titled(id, "renamed"))));
        library_changed(&api, json!({ "gameIds": ["x", "a"] }));
        advance(600).await;
        assert_eq!(api.get_game.count(), 2);
        assert_eq!(shown_title().as_deref(), Some("renamed"));

        library_changed(&api, json!({}));
        advance(600).await;
        assert_eq!(api.get_game.count(), 3);
        assert_eq!(api.get_library.count(), 0);
    });
}

#[test]
fn ignores_a_library_changed_for_other_games_however_many() {
    ui_test(async {
        let api = window();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        settle().await;
        library_changed(&api, json!({ "gameIds": many(200) }));
        advance(600).await;
        assert_eq!(api.get_game.count(), 1);
        assert_eq!(api.get_library.count(), 0);
    });
}

#[test]
fn takes_a_saved_game_the_playlist_only_for_the_running_game() {
    ui_test(async {
        let _api = window();
        RUNNING_GAME_STORE.set_game_id(Some("a"));
        settle().await;
        RUNNING_GAME_STORE.apply_game(titled("b", "other"));
        assert_eq!(shown_title().as_deref(), Some("a"));
        RUNNING_GAME_STORE.apply_game(titled("a", "saved"));
        assert_eq!(shown_title().as_deref(), Some("saved"));
    });
}

// --- the library store in the overlay page ---

#[test]
fn never_loads_the_library() {
    ui_test(async {
        let api = window();
        LIBRARY_STORE.refresh().await;
        assert_eq!(api.get_library.count(), 0);
        assert!(LIBRARY_STORE.with(|s| s.games.is_empty()));
    });
}

#[test]
fn never_refreshes_or_patches_on_library_changed() {
    ui_test(async {
        let api = window();
        // No ids (a scan), more than the per-game limit, and a few ids: none reach the library store.
        library_changed(&api, json!({}));
        library_changed(&api, json!({ "gameIds": many(80) }));
        library_changed(&api, json!({ "gameIds": ["a"], "movedTo": { "a": "b" } }));
        advance(600).await;
        assert_eq!(api.get_library.count(), 0);
        assert_eq!(api.get_game.count(), 0);
        assert!(LIBRARY_STORE.with(|s| s.moved_to.is_empty()));
    });
}
