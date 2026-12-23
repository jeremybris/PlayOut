use playout_shared::types::Game;
use serde_json::{json, Value};

use super::online_multiplayer::{
    is_competitive_online, known_online_multiplayer_ids, matches_online_multiplayer,
    online_multiplayer_label, ONLINE_ALL, ONLINE_CHOICES,
};
use super::platforms::locale_compare;

/// A game with this metadata (the TS tests cast `{ metadata }` to Game).
fn game(metadata: Value) -> Game {
    serde_json::from_value(json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "steam",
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
        "metadata": metadata,
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game")
}

fn tagged(tags: &[&str]) -> Game {
    game(json!({ "steamTags": { "tags": tags } }))
}

#[test]
fn online_multiplayer_filter_lists_all_online_multiplayer_first_then_its_choices_a_to_z() {
    let labels: Vec<&str> = ONLINE_CHOICES.iter().map(|c| c.label).collect();
    assert_eq!(
        labels,
        [
            "All Online Multiplayer",
            "All Competitive",
            "All Cooperative",
            "eSports",
            "Massively Multiplayer",
            "PvP",
            "Team Based"
        ]
    );
    let rest = &labels[1..];
    let mut sorted = rest.to_vec();
    sorted.sort_by(|a, b| locale_compare(a, b));
    assert_eq!(sorted, rest);
    assert_eq!(online_multiplayer_label(ONLINE_ALL), "Online Multiplayer");
    assert_eq!(online_multiplayer_label("pvp"), "All Competitive");
}

#[test]
fn all_cooperative_takes_steams_online_co_op_tag_any_case() {
    assert!(matches_online_multiplayer(
        &tagged(&["Online Co-op"]),
        "coop"
    ));
    assert!(!matches_online_multiplayer(
        &tagged(&["Local Co-Op"]),
        "coop"
    ));
    assert!(!matches_online_multiplayer(&tagged(&["PvP"]), "coop"));
}

#[test]
fn each_tag_choice_takes_its_own_steam_tag_massively_multiplayer_also_mmo() {
    for (id, tag) in [
        ("mmo", "Massively Multiplayer"),
        ("mmo", "MMO"),
        ("team", "Team-Based"),
        ("pvp", "Competitive"),
        ("versus", "PvP"),
        ("esports", "eSports"),
    ] {
        assert!(
            matches_online_multiplayer(&tagged(&["Action", tag]), id),
            "{id}: {tag}"
        );
    }
    // All Competitive: Competitive, eSports, PvP, Team-Based and Massively Multiplayer.
    for tag in [
        "Competitive",
        "eSports",
        "PvP",
        "Team-Based",
        "Massively Multiplayer",
        "MMO",
    ] {
        assert!(matches_online_multiplayer(&tagged(&[tag]), "pvp"), "{tag}");
    }
    assert!(!matches_online_multiplayer(
        &tagged(&["Online Co-Op"]),
        "pvp"
    ));
}

#[test]
fn all_online_multiplayer_takes_both_plus_team_based_and_mmo() {
    for tag in [
        "Online Co-Op",
        "Competitive",
        "eSports",
        "PvP",
        "Team-Based",
        "MMO",
        "Massively Multiplayer",
    ] {
        assert!(
            matches_online_multiplayer(&tagged(&[tag]), ONLINE_ALL),
            "{tag}"
        );
    }
    assert!(!matches_online_multiplayer(
        &tagged(&["Singleplayer"]),
        ONLINE_ALL
    ));
    // No Steam tags read: nothing matches.
    assert!(!matches_online_multiplayer(&game(json!({})), ONLINE_ALL));
}

#[test]
fn drops_saved_choices_it_does_not_know() {
    let saved: Vec<String> = ["pvp", "x", ONLINE_ALL].map(String::from).to_vec();
    assert_eq!(known_online_multiplayer_ids(&saved), ["pvp", ONLINE_ALL]);
}

#[test]
fn is_competitive_online_is_all_competitive() {
    for tag in [
        "Competitive",
        "esports",
        "PvP",
        "Team-Based",
        "Massively Multiplayer",
        "MMO",
    ] {
        assert!(is_competitive_online(&tagged(&["Action", tag])), "{tag}");
    }
    assert!(!is_competitive_online(&tagged(&["Online Co-Op", "Action"])));
    assert!(!is_competitive_online(&game(json!({}))));
}
