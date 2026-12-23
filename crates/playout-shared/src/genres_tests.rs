use serde_json::{json, Value};

use crate::genres::game_genres;
use crate::types::Game;

/// The TS `g(source, metadata)`: a game of that source with that metadata.
fn g(source: &str, metadata: Value) -> Game {
    serde_json::from_value(json!({
        "id": format!("{source}:x"),
        "source": source,
        "externalId": "x",
        "platformId": source,
        "title": "X",
        "sortTitle": "x",
        "installed": true,
        "launch": { "kind": "uri", "uri": "" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": metadata,
        "media": {},
        "metadataStatus": "done",
        "user": {}
    }))
    .expect("a game")
}

#[test]
fn shows_the_launch_box_genres_for_rom_games_only_the_scraped_ones_otherwise() {
    let lb = json!({ "genres": ["Adventure", "Puzzle"], "launchboxId": 50 });
    assert_eq!(
        game_genres(&g(
            "rom",
            json!({ "genres": ["Puzzle"], "launchboxGenres": lb })
        )),
        ["Adventure", "Puzzle"]
    );
    // GOG, Epic and other stores keep their scraped genres.
    assert_eq!(
        game_genres(&g(
            "gog",
            json!({ "genres": ["Puzzle"], "launchboxGenres": lb })
        )),
        ["Puzzle"]
    );
    assert_eq!(
        game_genres(&g(
            "epic",
            json!({ "genres": ["RPG"], "launchboxGenres": lb })
        )),
        ["RPG"]
    );
    assert_eq!(
        game_genres(&g("rom", json!({ "launchboxGenres": lb }))),
        ["Adventure", "Puzzle"]
    );
    assert_eq!(
        game_genres(&g(
            "steam",
            json!({ "genres": ["Action"], "launchboxGenres": lb })
        )),
        ["Action"]
    );
    // No LaunchBox genres (a miss, or LaunchBox not reached yet): the scraped ones.
    assert_eq!(
        game_genres(&g(
            "rom",
            json!({ "genres": ["RPG"], "launchboxGenres": { "missedAt": "x" } })
        )),
        ["RPG"]
    );
    assert_eq!(
        game_genres(&g("rom", json!({ "genres": ["RPG"] }))),
        ["RPG"]
    );
    assert_eq!(
        game_genres(&g(
            "rom",
            json!({ "genres": ["RPG"], "launchboxGenres": { "genres": ["  "] } })
        )),
        ["RPG"]
    );
    assert!(game_genres(&g("xbox", json!({}))).is_empty());
}
