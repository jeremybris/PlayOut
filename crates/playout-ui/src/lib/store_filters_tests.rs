//! The port of storeFilters.test.ts.

use std::collections::HashSet;

use indexmap::IndexMap;
use playout_shared::types::{Game, Platform, PlatformKind, SourceId};
use serde_json::json;

use super::store_filters::{
    game_family, is_store_filter, library_store_filters, matches_store_filter, pick_store,
    platform_kind_of, store_filter_label, GameFamily, StoreFilter, ALL_STORES, OTHER_PC,
    STORE_FILTERS,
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
        "launch": { "kind": "uri", "uri": "" },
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

fn kind_of(id: &str) -> Option<PlatformKind> {
    Some(match id {
        "pc" => PlatformKind::Pc,
        "snes" | "psx" => PlatformKind::System,
        _ => PlatformKind::Store,
    })
}

fn steam() -> Game {
    game("steam", "steam")
}
fn rom() -> Game {
    game("rom", "snes")
}
fn exe() -> Game {
    game("manual", "pc")
}

fn matches(game: &Game, picked: &[&str]) -> bool {
    let picked: HashSet<String> = picked.iter().map(|id| id.to_string()).collect();
    matches_store_filter(game, &picked, &kind_of)
}

fn offered(games: &[Game]) -> Vec<&'static str> {
    library_store_filters(games, &kind_of)
        .iter()
        .map(|s| s.id)
        .collect()
}

fn pick(picked: &[&str], value: &str) -> Vec<String> {
    let picked: Vec<String> = picked.iter().map(|id| id.to_string()).collect();
    pick_store(&picked, value)
}

// --- Filters > PC ------------------------------------------------------------------------------------------------

#[test]
fn names_the_stores_the_users_way_in_the_users_order_then_other() {
    let labels: Vec<String> = STORE_FILTERS.iter().map(StoreFilter::label).collect();
    assert_eq!(
        labels,
        [
            "Steam",
            "Epic",
            "G.O.G",
            "Xbox",
            "Ubisoft Connect",
            "EA App",
            "Battle.Net"
        ]
    );
    assert_eq!(store_filter_label("battlenet"), "Battle.Net");
    assert_eq!(store_filter_label(OTHER_PC), "Other");
}

#[test]
fn offers_the_stores_with_games_and_other_when_there_is_a_pc_game_from_outside_them() {
    let mut games = vec![game("gog", "gog"), steam(), rom()];
    assert_eq!(offered(&games), ["steam", "gog"]);
    games.push(exe());
    assert_eq!(offered(&games), ["steam", "gog", OTHER_PC]);
    assert_eq!(offered(&[]), Vec::<&str>::new());
    assert!(is_store_filter(SourceId::Ubisoft));
    assert!(!is_store_filter(SourceId::Rom));
}

#[test]
fn keeps_the_picked_stores_and_for_other_the_pc_games_from_outside_the_stores() {
    assert!(matches(&rom(), &[]));
    assert!(matches(&steam(), &["steam"]));
    assert!(!matches(&exe(), &["steam"]));
    assert!(matches(&exe(), &[OTHER_PC]));
    assert!(!matches(&steam(), &[OTHER_PC]));
    assert!(!matches(&rom(), &[OTHER_PC]));
}

// --- All Stores --------------------------------------------------------------------------------------------------

#[test]
fn keeps_every_pc_game_the_stores_and_others_and_no_emulation_game() {
    assert!(matches(&steam(), &[ALL_STORES]));
    assert!(matches(&exe(), &[ALL_STORES]));
    assert!(!matches(&rom(), &[ALL_STORES]));
    assert_eq!(store_filter_label(ALL_STORES), "All Stores");
}

#[test]
fn is_on_alone_off_when_pressed_again_and_replaced_by_a_store_or_other() {
    assert_eq!(pick(&["steam", OTHER_PC], ALL_STORES), [ALL_STORES]);
    assert_eq!(pick(&[ALL_STORES], ALL_STORES), Vec::<String>::new());
    assert_eq!(pick(&[ALL_STORES], "epic"), ["epic"]);
    assert_eq!(pick(&["epic"], OTHER_PC), ["epic", OTHER_PC]);
    assert_eq!(pick(&["epic", OTHER_PC], "epic"), [OTHER_PC]);
}

// --- game_family -------------------------------------------------------------------------------------------------

#[test]
fn splits_games_into_store_emulation_and_other_pc_games() {
    assert_eq!(game_family(&steam(), &kind_of), GameFamily::Store);
    assert_eq!(game_family(&rom(), &kind_of), GameFamily::Emulation);
    assert_eq!(game_family(&exe(), &kind_of), GameFamily::OtherPc);
    // A game added by hand on an emulated system's platform is an emulation game.
    assert_eq!(
        game_family(&game("manual", "psx"), &kind_of),
        GameFamily::Emulation
    );
}

/// Added with the port: the lookup made from the library's platforms goes where any other does.
#[test]
fn looks_the_kind_of_a_platform_up_in_the_library() {
    let psx: Platform = serde_json::from_value(json!({
        "id": "psx",
        "name": "PlayStation",
        "kind": "system",
        "icon": "playstation",
        "sortOrder": 1
    }))
    .expect("a platform");
    let kind_of = platform_kind_of(&IndexMap::from([(psx.id.clone(), psx)]));
    assert_eq!(kind_of("psx"), Some(PlatformKind::System));
    assert_eq!(kind_of("nope"), None);
    assert_eq!(
        game_family(&game("manual", "psx"), &kind_of),
        GameFamily::Emulation
    );
}
