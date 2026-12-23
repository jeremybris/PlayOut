use std::collections::HashSet;

use playout_shared::types::{Game, Platform, PlatformKind};
use serde_json::{json, Value};

use super::query::search_library;

fn game(id: &str, title: &str, platform_id: &str, metadata: Value) -> Game {
    let lower = title.to_lowercase();
    serde_json::from_value(json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": platform_id,
        "title": title,
        "sortTitle": lower.strip_prefix("the ").unwrap_or(&lower),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": metadata,
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game")
}

fn platforms() -> Vec<Platform> {
    vec![
        Platform {
            id: "steam".to_string(),
            name: "Steam".to_string(),
            short_name: None,
            kind: PlatformKind::Store,
            icon: "steam".to_string(),
            sort_order: 1,
            manufacturer: None,
            release_year: None,
        },
        Platform {
            id: "snes".to_string(),
            name: "Super Nintendo".to_string(),
            short_name: Some("SNES".to_string()),
            kind: PlatformKind::System,
            icon: "nintendo".to_string(),
            sort_order: 2,
            manufacturer: Some("Nintendo".to_string()),
            release_year: None,
        },
    ]
}

fn games() -> Vec<Game> {
    vec![
        game(
            "1",
            "Hades",
            "steam",
            json!({ "genres": ["Roguelike"], "developers": ["Supergiant Games"] }),
        ),
        game(
            "2",
            "Elden Ring",
            "steam",
            json!({ "genres": ["Action RPG"], "developers": ["FromSoftware"] }),
        ),
        game(
            "3",
            "Chrono Trigger",
            "snes",
            json!({ "genres": ["RPG"], "developers": ["Square"] }),
        ),
        game(
            "4",
            "Super Metroid",
            "snes",
            json!({ "genres": ["Action"], "publishers": ["Nintendo"] }),
        ),
    ]
}

/// The ids `query` finds, in order.
fn found(query: &str) -> Vec<String> {
    search_library(&games(), &platforms(), query)
        .into_iter()
        .map(|g| g.id)
        .collect()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

// describe('searchLibrary')

#[test]
fn returns_nothing_for_an_empty_query() {
    assert_eq!(
        search_library(&games(), &platforms(), "   "),
        Vec::<Game>::new()
    );
}

#[test]
fn puts_title_matches_before_field_matches() {
    let ids = found("super");
    // 'Super Metroid' by title first, then Hades (Supergiant) and Chrono Trigger (Super Nintendo).
    assert_eq!(ids[0], "4");
    assert_eq!(sorted(ids[1..].to_vec()), ["1", "3"]);
}

#[test]
fn matches_platform_name_short_name_and_manufacturer() {
    assert_eq!(sorted(found("snes")), ["3", "4"]);
    assert_eq!(sorted(found("nintendo")), ["3", "4"]);
}

#[test]
fn matches_genre_and_developer() {
    assert_eq!(found("roguelike"), ["1"]);
    assert_eq!(found("fromsoftware"), ["2"]);
}

#[test]
fn requires_every_word_to_match() {
    assert_eq!(found("rpg snes"), ["3"]);
    assert_eq!(found("rpg steam"), ["2"]);
}

#[test]
fn never_lists_a_game_twice() {
    let ids = found("super nintendo");
    let unique: HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len());
}
