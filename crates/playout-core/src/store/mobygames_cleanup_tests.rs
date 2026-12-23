// Port of src/main/store/mobygames-cleanup.test.ts.
//
// MobyGames support (and Nucleus Co-op) was removed: what it left in the user's files goes away.

use std::fs;

use serde_json::json;

use super::library_store::LibraryStore;
use super::settings_store::SettingsStore;

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-moby-")
        .tempdir()
        .unwrap()
}

#[tokio::test]
async fn drops_a_games_moby_score_igdb_rating_and_backloggd_rating_on_load_and_keeps_the_rest_of_its_metadata(
) {
    let dir = temp_dir();
    let file = dir.path().join("library.json");
    fs::write(
        &file,
        json!({
            "version": 1,
            "games": {
                "a": {
                    "id": "a",
                    "metadata": {
                        "genres": ["RPG"],
                        "moby": { "score": 8.4, "id": 1 },
                        "igdbRating": { "score": 84, "id": 2 },
                        "backloggdRating": { "score": 4.5, "igdbId": 3 }
                    }
                }
            },
            "platforms": {},
            "sources": {}
        })
        .to_string(),
    )
    .unwrap();
    let store = LibraryStore::new(file.clone());
    store.load().await.unwrap();
    let game = store.get_game("a").expect("the game loads");
    assert_eq!(
        serde_json::to_value(&game.metadata).unwrap(),
        json!({ "genres": ["RPG"] })
    );
    // They go from the file with the next save too.
    store.upsert(game);
    store.flush().await;
    let text = fs::read_to_string(&file).unwrap();
    assert!(!text.contains("moby") && !text.contains("igdbRating") && !text.contains("backloggd"));
}

#[tokio::test]
async fn drops_a_games_nucleus_co_op_handler_match_and_co_op_setup_on_load_keeping_launchboxs_co_op_count(
) {
    let dir = temp_dir();
    let file = dir.path().join("library.json");
    fs::write(
        &file,
        json!({
            "version": 1,
            "games": {
                "a": {
                    "id": "a",
                    "metadata": {
                        "genres": ["Action"],
                        "localPlayers": { "max": 4, "coop": true },
                        "coop": { "archive": "handler-1-v2.nc", "maxPlayers": 4, "matchedBy": "title" }
                    },
                    "user": { "titleOverride": "Mine", "coop": { "players": 2, "risksAccepted": true } }
                }
            },
            "platforms": {},
            "sources": {}
        })
        .to_string(),
    )
    .unwrap();
    let store = LibraryStore::new(file);
    store.load().await.unwrap();
    let game = store.get_game("a").expect("the game loads");
    assert_eq!(
        serde_json::to_value(&game.metadata).unwrap(),
        json!({ "genres": ["Action"], "localPlayers": { "max": 4, "coop": true } })
    );
    assert_eq!(
        serde_json::to_value(&game.user).unwrap(),
        json!({ "titleOverride": "Mine" })
    );
}

#[tokio::test]
async fn writes_settings_json_once_without_the_mobygames_key_keeping_every_other_setting() {
    let dir = temp_dir();
    let file = dir.path().join("settings.json");
    fs::write(
        &file,
        json!({
            "version": 2,
            "scrapers": {
                "mobygames": { "apiKey": "fake-moby-key" },
                "steamgriddb": { "apiKey": "fake-sgdb-key" }
            }
        })
        .to_string(),
    )
    .unwrap();
    let store = SettingsStore::new(file.clone());
    let settings = store.load().await.unwrap();
    assert_eq!(settings.scrapers.steamgriddb.api_key, "fake-sgdb-key");
    store.flush().await;
    let text = fs::read_to_string(&file).unwrap();
    assert!(!text.contains("mobygames"));
    assert!(!text.contains("fake-moby-key"));
    assert!(text.contains("fake-sgdb-key"));
}

// TS spied on JsonStore.replace; here the file itself tells: a load that replaced the settings would schedule a
// write, and one that did not leaves the file as it was.
#[tokio::test]
async fn does_not_rewrite_a_settings_json_without_mobygames() {
    let dir = temp_dir();
    let file = dir.path().join("settings.json");
    let saved =
        json!({ "version": 2, "scrapers": { "steamgriddb": { "apiKey": "fake-sgdb-key" } } })
            .to_string();
    fs::write(&file, &saved).unwrap();
    SettingsStore::new(file.clone()).load().await.unwrap();
    // Longer than the store's debounce (250 ms): a scheduled write would have landed.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(fs::read_to_string(&file).unwrap(), saved);
}
