//! The port of favorite.test.ts.

use std::sync::Arc;

use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, RemoteLibrary};
use serde_json::json;

use super::favorite::{can_favorite, is_favorite, toggle_favorite};
use super::install_queue_tests::api::TestApi;
use super::install_queue_tests::{game, toasts};
use super::settings::{current_settings, SETTINGS_STORE};
use super::streaming::STREAMING_STORE;
use crate::store::Shared;
use crate::testing::{settle, ui_test};

const ID: &str = "remote:host-1:steam:9";

fn host_game(favorite: bool) -> Game {
    game(
        ID,
        "Celeste",
        json!({
            "externalId": "9",
            "installed": false,
            "favorite": favorite,
            "remote": {
                "hostId": "host-1",
                "hostName": "Living Room",
                "hostGameId": "steam:9",
                "streamable": true,
                "downloadable": false
            }
        }),
    )
}

fn show_remote(game: Game) {
    STREAMING_STORE.set_state(|s| {
        s.remote = Some(Shared::new(RemoteLibrary {
            games: vec![game],
            ..Default::default()
        }));
    });
}

fn sync_favorites(on: bool) {
    let mut settings = default_settings();
    settings.streaming.sync_favorites = on;
    SETTINGS_STORE.set_state(|s| s.settings = Some(Shared::new(settings)));
}

/// `beforeEach`.
fn set_up() -> Arc<TestApi> {
    let api = TestApi::provide();
    api.set_remote_favorite.always(|_| Ok(()));
    sync_favorites(true);
    api
}

// describe("a paired host's game")

#[test]
fn is_a_favourite_when_its_host_s_is() {
    ui_test(async {
        set_up();
        show_remote(host_game(true));
        assert!(is_favorite(ID));
        show_remote(host_game(false));
        assert!(!is_favorite(ID));
    });
}

#[test]
fn toggles_on_its_host_through_set_remote_favorite_never_update_game() {
    ui_test(async {
        let api = set_up();
        show_remote(host_game(false));
        toggle_favorite(ID);
        settle().await;
        assert_eq!(api.set_remote_favorite.calls(), [(ID.to_string(), true)]);
        assert_eq!(api.update_game.count(), 0);
        assert_eq!(toasts(), ["success:Added Celeste to favourites"]);
    });
}

#[test]
fn cannot_be_a_favourite_while_the_favourites_sync_is_off() {
    ui_test(async {
        let api = set_up();
        sync_favorites(false);
        show_remote(host_game(false));
        let settings = current_settings();
        assert!(!can_favorite(&host_game(false), Some(&settings)));
        assert!(can_favorite(&game("g", "G", json!({})), Some(&settings)));
        toggle_favorite(ID);
        settle().await;
        assert_eq!(api.set_remote_favorite.count(), 0);
    });
}

#[test]
fn shows_the_host_s_refusal() {
    ui_test(async {
        let api = set_up();
        api.set_remote_favorite
            .reject_once("Living Room could not be reached");
        show_remote(host_game(false));
        toggle_favorite(ID);
        settle().await;
        assert_eq!(toasts(), ["error:Living Room could not be reached"]);
    });
}
