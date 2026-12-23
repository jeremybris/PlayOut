use std::collections::HashSet;

use playout_shared::types::{Game, Platform, PlatformKind};
use serde_json::json;

use super::platform_filters::{
    library_platform_filters, matches_platform_filter, pick_platform, PlatformFilter,
    ALL_ROM_PLATFORMS,
};

fn game(source: &str, platform_id: &str) -> Game {
    serde_json::from_value(json!({
        "id": format!("{source}:1"),
        "source": source,
        "externalId": "1",
        "platformId": platform_id,
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game")
}

fn rom() -> Game {
    game("rom", "snes")
}
fn steam() -> Game {
    game("steam", "steam")
}
fn exe() -> Game {
    game("manual", "pc")
}

fn platform(id: &str, kind: PlatformKind) -> Platform {
    Platform {
        id: id.to_string(),
        name: id.to_string(),
        short_name: None,
        kind,
        icon: String::new(),
        sort_order: 0,
        manufacturer: None,
        release_year: None,
    }
}

fn kind_of(id: &str) -> Option<PlatformKind> {
    Some(match id {
        "pc" => PlatformKind::Pc,
        "snes" | "nes" | "psx" => PlatformKind::System,
        _ => PlatformKind::Store,
    })
}

fn matches(game: &Game, picked: &[&str]) -> bool {
    let picked: HashSet<String> = picked.iter().map(|id| id.to_string()).collect();
    matches_platform_filter(game, &picked, &kind_of)
}

fn pick(picked: &[&str], value: &str) -> Vec<String> {
    let picked: Vec<String> = picked.iter().map(|id| id.to_string()).collect();
    pick_platform(&picked, value)
}

#[test]
fn library_platform_filters_offers_the_emulated_systems_with_games_never_stores_or_plain_pc_games()
{
    let platforms = [
        platform("steam", PlatformKind::Store),
        platform("pc", PlatformKind::Pc),
        platform("snes", PlatformKind::System),
        platform("psx", PlatformKind::System),
    ];
    let games = [rom(), steam(), exe()];
    assert_eq!(
        library_platform_filters(&games, &platforms, |id| id.to_uppercase()),
        [PlatformFilter {
            id: "snes".to_string(),
            label: "SNES".to_string()
        }]
    );
}

#[test]
fn matches_platform_filter_keeps_every_game_when_nothing_is_picked() {
    for g in [rom(), steam(), exe()] {
        assert!(matches(&g, &[]));
    }
}

#[test]
fn matches_platform_filter_keeps_every_emulation_game_and_no_store_or_other_pc_game_for_all_platforms(
) {
    let all = [ALL_ROM_PLATFORMS];
    assert!(matches(&rom(), &all));
    assert!(matches(&game("manual", "psx"), &all));
    assert!(!matches(&steam(), &all));
    assert!(!matches(&exe(), &all));
}

#[test]
fn matches_platform_filter_keeps_the_games_of_the_picked_platforms() {
    assert!(matches(&rom(), &["snes"]));
    assert!(!matches(&rom(), &["nes"]));
}

#[test]
fn pick_platform_turns_all_platforms_on_alone_and_off_when_pressed_again() {
    assert_eq!(pick(&[], ALL_ROM_PLATFORMS), [ALL_ROM_PLATFORMS]);
    assert_eq!(
        pick(&["snes", "nes"], ALL_ROM_PLATFORMS),
        [ALL_ROM_PLATFORMS]
    );
    assert_eq!(
        pick(&[ALL_ROM_PLATFORMS], ALL_ROM_PLATFORMS),
        Vec::<String>::new()
    );
}

#[test]
fn pick_platform_replaces_all_platforms_with_a_platform_and_toggles_platforms() {
    assert_eq!(pick(&[ALL_ROM_PLATFORMS], "snes"), ["snes"]);
    assert_eq!(pick(&["snes"], "nes"), ["snes", "nes"]);
    assert_eq!(pick(&["snes", "nes"], "snes"), ["nes"]);
}
