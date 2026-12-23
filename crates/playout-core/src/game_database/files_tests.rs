//! Port of `src/main/game-database/files.test.ts`.

use playout_shared::game_database::GAME_DB_RELEASE_DATE_RE;
use serde_json::{json, Value};

use super::files::{
    enqueue_game, is_shard_path, normalize_index, normalize_queue, normalize_sent, QueuedGame,
    MAX_QUEUED_GAMES,
};
use crate::metadata_edits::schema::RELEASE_DATE_RE;

const AT: &str = "2026-11-24T12:00:00.000Z";

fn as_json<T: serde::Serialize>(value: &Option<T>) -> Value {
    serde_json::to_value(value).expect("serializable")
}

fn queued(game_id: &str, key: &str) -> QueuedGame {
    QueuedGame {
        game_id: game_id.to_string(),
        key: key.to_string(),
        queued_at: AT.to_string(),
    }
}

// Here rather than in the shared crate's game_database tests: the shared crate cannot use the core's.
#[test]
fn uses_the_same_release_date_rule_as_the_metadata_editor() {
    assert_eq!(GAME_DB_RELEASE_DATE_RE.as_str(), RELEASE_DATE_RE.as_str());
}

#[test]
fn accepts_only_shard_paths_inside_data() {
    assert!(is_shard_path("data/steam/03.csv"));
    assert!(is_shard_path("data/rom/15.csv"));
    assert!(!is_shard_path("data/../x/03.csv"));
    assert!(!is_shard_path("data/steam/3.csv"));
    assert!(!is_shard_path("../data/steam/03.csv"));
    assert!(!is_shard_path("data/Steam/03.csv"));
}

#[test]
fn drops_damaged_index_entries_never_throws() {
    assert_eq!(normalize_index(&Value::Null), None);
    assert_eq!(normalize_index(&json!([])), None);
    assert_eq!(
        as_json(&normalize_index(&json!({
            "shards": {
                "data/steam/03.csv": { "etag": "\"a\"", "fetchedAt": AT },
                "data/gog/01.csv": { "fetchedAt": AT, "etag": 5 },
                "data/../evil/01.csv": { "fetchedAt": AT },
                "data/ps2/02.csv": { "fetchedAt": "yesterday" },
                "data/psx/04.csv": "x"
            }
        }))),
        json!({
            "version": 1,
            "shards": {
                "data/steam/03.csv": { "etag": "\"a\"", "fetchedAt": AT },
                "data/gog/01.csv": { "fetchedAt": AT }
            }
        })
    );
    assert_eq!(
        as_json(&normalize_index(&json!({ "shards": "x" }))),
        json!({ "version": 1, "shards": {} })
    );
}

#[test]
fn keeps_valid_queued_games_once_per_key_the_newest_within_the_cap() {
    assert_eq!(
        as_json(&normalize_queue(&json!({
            "items": [
                { "gameId": "steam:620", "key": "steam-620", "queuedAt": AT },
                { "gameId": "steam:620", "key": "steam-620", "queuedAt": AT },
                { "gameId": "gog:1", "key": "GOG 1", "queuedAt": AT },
                { "gameId": "", "key": "gog-1" },
                { "gameId": "gog:2", "key": "gog-2" },
                7
            ]
        }))),
        json!({
            "version": 1,
            "items": [
                { "gameId": "steam:620", "key": "steam-620", "queuedAt": AT },
                { "gameId": "gog:2", "key": "gog-2", "queuedAt": "1970-01-01T00:00:00.000Z" }
            ]
        })
    );
    let mut items = enqueue_game(&[], queued("a", "steam-1"));
    items = enqueue_game(&items, queued("a", "steam-1"));
    assert_eq!(items.len(), 1);
    for i in 2..=MAX_QUEUED_GAMES + 1 {
        items = enqueue_game(&items, queued(&format!("g{i}"), &format!("steam-{i}")));
    }
    assert_eq!(items.len(), MAX_QUEUED_GAMES);
    assert_eq!(items[0].key, "steam-2");
}

#[test]
fn keeps_the_sent_keys_with_a_known_result() {
    assert_eq!(
        as_json(&normalize_sent(&json!({
            "keys": {
                "steam-620": { "at": AT, "result": "added" },
                "gog-1": { "at": AT, "result": "present" },
                "ps2-x": { "at": AT, "result": "refused" },
                "ps2-y": { "at": AT, "result": "maybe" },
                "Bad Key": { "at": AT, "result": "added" },
                "ps2-z": { "result": "added" }
            }
        }))),
        json!({
            "version": 1,
            "keys": {
                "steam-620": { "at": AT, "result": "added" },
                "gog-1": { "at": AT, "result": "present" },
                "ps2-x": { "at": AT, "result": "refused" }
            }
        })
    );
}
