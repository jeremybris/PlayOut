use serde_json::{json, Value};

use crate::library_game::{
    game_details, into_library_game, left_out_keys, library_game, screen_remote_library,
    screen_snapshot,
};
use crate::types::{Game, LibrarySnapshot, RemoteLibrary};

/// A game with this id, title and metadata (the TS tests cast partial objects to Game).
fn game(id: &str, title: &str, metadata: Value) -> Game {
    serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": title,
        "sortTitle": title.to_lowercase(),
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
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

fn full() -> Game {
    game(
        "steam:620",
        "Portal 2",
        json!({
            "description": "A long description ™",
            "shortDescription": "Short",
            "steamScreenshots": { "items": [{ "thumbnail": "t", "full": "f" }], "updatedAt": "2026-11-01" },
            "genres": ["Puzzle"],
            "links": { "store": "https://store.steampowered.com/app/620" },
            "sources": { "igdb": "72", "art:hero:missing": "2026-11-01" },
            "storage": { "bytes": 10, "how": "steam", "checkedAt": "2026-11-01" },
            "nameMatchRules": 2,
            "nameMatchChecked": { "rules": 2, "sources": ["igdb"] },
            "rematch": "title",
            "rematchTried": { "at": "2026-11-01", "count": 1 },
            "scrapeMissed": { "at": "2026-11-01", "count": 1 },
            "coverMissing": { "at": "2026-11-01", "count": 1 }
        }),
    )
}

// libraryGame

#[test]
fn leaves_out_the_game_page_s_long_fields_and_the_scrapers_bookkeeping_and_keeps_the_rest() {
    let slim = library_game(&full());
    assert_eq!(
        serde_json::to_value(&slim.metadata).expect("metadata as JSON"),
        json!({
            "genres": ["Puzzle"],
            "links": { "store": "https://store.steampowered.com/app/620" },
            "sources": { "igdb": "72", "art:hero:missing": "2026-11-01" },
            "storage": { "bytes": 10, "how": "steam", "checkedAt": "2026-11-01" }
        })
    );
    assert_eq!(slim.title, "Portal 2");
    // The owning form gives the same game.
    assert_eq!(into_library_game(full()), slim);
    // Every left-out field was in the full game, and none is in the slim one.
    let stored = serde_json::to_value(full().metadata).expect("metadata as JSON");
    let shown = serde_json::to_value(&slim.metadata).expect("metadata as JSON");
    for key in left_out_keys() {
        assert!(stored.get(key).is_some(), "{key}");
        assert!(shown.get(key).is_none(), "{key}");
    }
}

#[test]
fn never_changes_the_stored_game_and_gives_a_game_without_them_back_as_it_is() {
    let game_ = full();
    library_game(&game_);
    assert_eq!(
        game_.metadata.description.as_deref(),
        Some("A long description ™")
    );
    assert_eq!(game_.metadata.rematch.as_deref(), Some("title"));
    let plain = game("rom:x", "X", json!({ "genres": ["RPG"] }));
    assert_eq!(library_game(&plain), plain);
    let bare = game("rom:y", "Y", json!({}));
    assert_eq!(library_game(&bare), bare);
}

#[test]
fn slims_the_snapshot_and_the_remote_library_keeping_their_other_fields() {
    let snapshot = screen_snapshot(&LibrarySnapshot {
        games: vec![full()],
        platforms: Vec::new(),
        generated_at: "now".to_string(),
    });
    assert_eq!(snapshot.generated_at, "now");
    assert_eq!(snapshot.games[0].metadata.description, None);
    let remote: RemoteLibrary = serde_json::from_value(json!({
        "games": [serde_json::to_value(full()).expect("a game as JSON")],
        "alsoOnHost": { "steam:1": [] },
        "updatedAt": "then"
    }))
    .expect("a remote library");
    let shown = screen_remote_library(&remote);
    assert_eq!(shown.also_on_host, remote.also_on_host);
    assert_eq!(shown.updated_at, "then");
    assert_eq!(shown.games[0].metadata.steam_screenshots, None);
    assert_eq!(
        remote.games[0]
            .metadata
            .steam_screenshots
            .as_ref()
            .map(|screenshots| screenshots.items.len()),
        Some(1)
    );
}

// gameDetails

#[test]
fn gives_the_long_fields_the_game_has_and_nothing_else() {
    assert_eq!(
        serde_json::to_value(game_details(&full())).expect("details as JSON"),
        json!({
            "description": "A long description ™",
            "shortDescription": "Short",
            "steamScreenshots": { "items": [{ "thumbnail": "t", "full": "f" }], "updatedAt": "2026-11-01" }
        })
    );
    assert_eq!(
        serde_json::to_value(game_details(&game("rom:x", "X", json!({}))))
            .expect("details as JSON"),
        json!({})
    );
}
