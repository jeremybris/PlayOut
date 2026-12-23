use playout_shared::types::{Game, StorageDrive};
use serde_json::{json, Value};

use super::storage_view::*;

const GB: i64 = 1024 * 1024 * 1024;
const AT: &str = "2026-11-01T00:00:00.000Z";

fn game(id: &str, over: Value) -> Game {
    let mut fields = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": id,
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": AT,
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for (key, value) in over.as_object().into_iter().flatten() {
        fields[key.as_str()] = value.clone();
    }
    serde_json::from_value(fields).expect("a game")
}

/// The entry of a game with nothing known but these.
fn entry(id: &str, bytes: Option<i64>, estimate: bool, path: Option<&str>) -> StorageGame {
    StorageGame {
        game: game(id, json!({})),
        bytes,
        estimate,
        path: path.map(str::to_string),
    }
}

fn drives() -> Vec<StorageDrive> {
    vec![
        StorageDrive {
            root: "C:\\".to_string(),
            label: None,
            total_bytes: 1000 * GB,
            free_bytes: 200 * GB,
        },
        StorageDrive {
            root: "D:\\".to_string(),
            label: Some("Games".to_string()),
            total_bytes: 2000 * GB,
            free_bytes: 600 * GB,
        },
    ]
}

/// `toBeCloseTo` (two digits).
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 0.005,
        "{actual} is not close to {expected}"
    );
}

// --- storageGames ---------------------------------------------------------------------------------------------------

#[test]
fn lists_the_games_on_this_pc_largest_first_unknown_sizes_last() {
    let list = storage_games(&[
        game(
            "small",
            json!({ "installSize": { "bytes": 2 * GB, "how": "folder", "path": "C:/s", "measuredAt": AT } }),
        ),
        game(
            "big",
            json!({ "installSize": { "bytes": 90 * GB, "how": "folder", "path": "C:/b", "measuredAt": AT } }),
        ),
        game("unknown", json!({})),
        game("typed", json!({ "user": { "installSize": 40 * GB } })),
        // Not on this PC: not installed, or a paired host's game.
        game("store", json!({ "installed": false })),
        game(
            "remote:host:x",
            json!({
                "remote": {
                    "hostId": "h", "hostName": "h", "hostGameId": "x", "streamable": false, "downloadable": false
                }
            }),
        ),
    ]);
    let shown: Vec<(&str, Option<i64>)> =
        list.iter().map(|g| (g.game.id.as_str(), g.bytes)).collect();
    assert_eq!(
        shown,
        [
            ("big", Some(90 * GB)),
            ("typed", Some(40 * GB)),
            ("small", Some(2 * GB)),
            ("unknown", None),
        ]
    );
}

#[test]
fn uses_the_store_s_figure_as_an_estimate_when_the_folder_could_not_be_measured() {
    let list = storage_games(&[game(
        "shared",
        json!({
            "installSize": {
                "bytes": 0, "how": "folder", "path": "C:/x", "measuredAt": AT, "unmeasurable": true
            },
            "metadata": { "storage": { "bytes": 12 * GB, "how": "steam", "checkedAt": AT } }
        }),
    )]);
    assert_eq!(list[0].bytes, Some(12 * GB));
    assert!(list[0].estimate);
    assert_eq!(list[0].path.as_deref(), Some("C:/x"));
}

#[test]
fn includes_a_game_played_from_its_recompilation_its_disc_image_deleted() {
    let list = storage_games(&[game(
        "rom",
        json!({
            "source": "rom",
            "installed": false,
            "romRemoved": {
                "at": AT,
                "recompId": "r",
                "romPath": "D:/x.iso",
                "installSize": { "bytes": 5 * GB, "how": "file", "path": "D:/x.iso", "measuredAt": AT }
            }
        }),
    )]);
    let bytes: Vec<Option<i64>> = list.iter().map(|g| g.bytes).collect();
    assert_eq!(bytes, [Some(5 * GB)]);
}

// --- storageTotals --------------------------------------------------------------------------------------------------

#[test]
fn adds_the_drives_up_other_is_size_minus_free_minus_the_games() {
    let t = storage_totals(
        &drives(),
        &[
            entry("a", Some(1500 * GB), false, None),
            entry("b", None, false, None),
        ],
    );
    assert_eq!(t.total, 3000 * GB);
    assert_eq!(t.free, 800 * GB);
    assert_eq!(t.games, 1500 * GB);
    assert_eq!(t.other, 700 * GB);
    assert_close(t.games_share, 0.5);
    assert_close(t.other_share, 700.0 / 3000.0);
}

#[test]
fn never_lets_the_games_estimates_count_for_more_than_the_used_space() {
    let t = storage_totals(&drives(), &[entry("a", Some(5000 * GB), true, None)]);
    assert_eq!(t.games, 2200 * GB);
    assert_eq!(t.other, 0);
}

#[test]
fn counts_only_games_on_the_drives_in_the_bar_and_a_folder_inside_another_game_once() {
    let t = storage_totals(
        &drives(),
        &[
            entry("main", Some(100 * GB), false, Some("D:\\Games\\Big")),
            // A second entry for the game's launcher, inside its folder: already counted.
            entry("launcher", Some(100 * GB), false, Some("d:/games/big/")),
            // On a USB drive the bar does not show.
            entry("usb", Some(50 * GB), false, Some("F:\\Games\\Small")),
            entry("c", Some(10 * GB), false, Some("C:\\Games\\Tiny")),
        ],
    );
    assert_eq!(t.games, 110 * GB);
}

#[test]
fn shows_nothing_for_no_drives() {
    let t = storage_totals(&[], &[]);
    assert_eq!(t.total, 0);
    assert_eq!(t.games_share, 0.0);
    assert_eq!(t.other_share, 0.0);
}
