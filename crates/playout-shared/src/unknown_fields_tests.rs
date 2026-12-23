// Port-only: a TypeScript object keeps the fields its type does not name; the records of the library keep them too.

use serde_json::{json, Value};

use crate::library_game::{game_details, library_game};
use crate::types::{Game, GameUserData, GameUserDataPatch, PlaySession};

/// A game as a newer PlayOut might have written it: a field this version does not know in every record that keeps them.
fn newer_game() -> Value {
    json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": true,
        "playtimeMinutes": 90,
        "playCount": 3,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {
            "description": "Long",
            "genres": ["Puzzle"],
            "rating": 95,
            "moods": ["Funny"],
            "ageRating": null
        },
        "media": { "cover": "media://steam:620/cover.jpg", "banner": "media://steam:620/banner.jpg" },
        "metadataStatus": "done",
        "user": {
            "notes": "Mine",
            "launch": { "defaultId": "default", "monitor": 2 },
            "performance": { "profile": "dynamic", "targetFps": 60, "fanCurve": [30, 60.5] },
            "shelf": { "row": 1 }
        },
        "extra": { "appId": 620 },
        "rank": 7,
        "archivedAt": null
    })
}

fn read(value: Value) -> Game {
    serde_json::from_value(value).expect("a game")
}

fn written(game: &Game) -> Value {
    serde_json::to_value(game).expect("a game as JSON")
}

#[test]
fn a_game_keeps_the_fields_this_version_does_not_know_wherever_they_are() {
    let game = read(newer_game());
    assert_eq!(game.unknown.get("rank"), Some(&json!(7)));
    assert_eq!(written(&game), newer_game());
    // As text too, and once each: a key written twice would not read back.
    let text = serde_json::to_string(&game).expect("a game as text");
    assert_eq!(text.matches("\"rank\"").count(), 1);
    assert_eq!(
        serde_json::from_str::<Game>(&text).expect("the game again"),
        game
    );
}

#[test]
fn a_known_field_is_never_among_the_unknown_ones() {
    let mut value = newer_game();
    value["owned"] = Value::Null;
    let game = read(value);
    let names: Vec<&String> = game.unknown.keys().collect();
    assert_eq!(names, ["rank", "archivedAt"]);
    assert!(game.metadata.unknown.keys().eq(["moods", "ageRating"]));
    // `extra` is a field of its own, not the place of the unknown ones.
    assert_eq!(
        game.extra.as_ref().and_then(|extra| extra.get("appId")),
        Some(&json!(620))
    );
}

#[test]
fn the_order_of_the_unknown_fields_makes_no_other_game() {
    let mut a = read(newer_game());
    let mut b = a.clone();
    a.unknown = json!({ "x": 1, "y": 2 }).as_object().cloned().unwrap();
    b.unknown = json!({ "y": 2, "x": 1 }).as_object().cloned().unwrap();
    assert_eq!(a, b);
    b.unknown.insert("x".to_string(), json!(3));
    assert_ne!(a, b);
}

#[test]
fn the_screens_get_them_too() {
    let game = read(newer_game());
    let mut expected = newer_game();
    expected["metadata"]
        .as_object_mut()
        .unwrap()
        .shift_remove("description");
    assert_eq!(written(&library_game(&game)), expected);
    assert_eq!(game_details(&game).description.as_deref(), Some("Long"));
}

#[test]
fn a_play_session_keeps_them() {
    let session = json!({
        "id": "s_1",
        "gameId": "steam:620",
        "startedAt": "2026-01-01T00:00:00.000Z",
        "endedAt": "2026-01-01T01:00:00.000Z",
        "minutes": 60,
        "device": { "name": "Deck" },
        "mood": null
    });
    let read: PlaySession = serde_json::from_value(session.clone()).expect("a session");
    assert_eq!(read.minutes, 60);
    assert_eq!(serde_json::to_value(&read).unwrap(), session);
}

#[test]
fn a_patch_of_the_users_data_keeps_what_the_screens_cannot_send_back() {
    let mut user: GameUserData = serde_json::from_value(newer_game()["user"].clone()).unwrap();
    let patch = |value: Value| -> GameUserDataPatch { serde_json::from_value(value).unwrap() };
    patch(json!({
        "launch": { "alwaysAsk": true },
        "performance": { "profile": "silent" },
        "notes": null
    }))
    .apply_to(&mut user);
    assert_eq!(
        serde_json::to_value(&user).unwrap(),
        json!({
            "launch": { "alwaysAsk": true, "monitor": 2 },
            "performance": { "profile": "silent", "fanCurve": [30, 60.5] },
            "shelf": { "row": 1 }
        })
    );
    // Cleared is cleared, whole.
    patch(json!({ "launch": null, "performance": null })).apply_to(&mut user);
    assert_eq!(
        serde_json::to_value(&user).unwrap(),
        json!({ "shelf": { "row": 1 } })
    );
}
