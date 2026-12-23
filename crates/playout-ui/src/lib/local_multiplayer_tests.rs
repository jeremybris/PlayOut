use playout_shared::types::Game;
use serde_json::{json, Value};

use super::local_multiplayer::{
    has_local_multiplayer_tag, known_local_multiplayer_ids, local_multiplayer_label,
    local_player_count, matches_local_multiplayer, LOCAL_ALL, PLAYER_BANDS,
};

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

fn players(max: i64) -> Game {
    game(json!({ "localPlayers": { "max": max } }))
}

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|id| id.to_string()).collect()
}

#[test]
fn local_multiplayer_filter_lists_the_player_counts_in_order() {
    assert_eq!(
        PLAYER_BANDS.iter().map(|b| b.label()).collect::<Vec<_>>(),
        ["2 Players", "3-4 Players", "5+ Players"]
    );
    assert_eq!(local_multiplayer_label(LOCAL_ALL), "Local Multiplayer");
    assert_eq!(local_multiplayer_label("3-4"), "3-4 Players");
    assert_eq!(local_multiplayer_label("5+"), "5+ Players");
}

#[test]
fn local_multiplayer_filter_counts_players_from_launch_box() {
    assert_eq!(local_player_count(&players(2)), Some(2));
    // Online player counts (more than eight) are not local.
    assert_eq!(local_player_count(&players(32)), None);
    assert_eq!(local_player_count(&game(json!({}))), None);
}

#[test]
fn local_multiplayer_filter_puts_a_game_in_each_band_its_count_falls_in() {
    assert!(!matches_local_multiplayer(&players(1), "2"));
    assert!(!matches_local_multiplayer(&players(2), "3-4"));
    assert!(matches_local_multiplayer(&players(3), "3-4"));
    assert!(matches_local_multiplayer(&players(2), "2"));
    assert!(matches_local_multiplayer(&players(4), "3-4"));
    assert!(!matches_local_multiplayer(&players(5), "3-4"));
    assert!(matches_local_multiplayer(&players(5), "5+"));
    assert!(matches_local_multiplayer(&players(8), "5+"));
    assert!(!matches_local_multiplayer(&players(4), "5+"));
    assert!(!matches_local_multiplayer(&game(json!({})), "2"));
}

#[test]
fn all_local_multiplayer_takes_steams_local_tags() {
    for tag in [
        "4 Player Local",
        "Co-op Campaign",
        "Local Co-Op",
        "Local Multiplayer",
        "Split Screen",
    ] {
        let g = game(json!({ "steamTags": { "tags": ["Action", tag] } }));
        assert!(has_local_multiplayer_tag(&g), "{tag}");
        assert!(matches_local_multiplayer(&g, LOCAL_ALL), "{tag}");
    }
    assert!(!matches_local_multiplayer(
        &game(json!({ "steamTags": { "tags": ["Online Co-Op"] } })),
        LOCAL_ALL
    ));
    assert!(!matches_local_multiplayer(&players(4), LOCAL_ALL));
}

#[test]
fn party_games_and_s_o_games_are_all_local_multiplayer_games_of_a_how_long_to_beat_length() {
    fn local(main: Option<f64>) -> Game {
        let mut metadata = json!({ "steamTags": { "tags": ["Local Co-Op"] } });
        if let Some(main) = main {
            metadata["hltb"] = json!({ "main": main });
        }
        game(metadata)
    }
    let matches = |hours: f64, id: &str| matches_local_multiplayer(&local(Some(hours)), id);
    assert_eq!(local_multiplayer_label("party"), "Party Games");
    assert_eq!(local_multiplayer_label("so"), "S.O. Games");
    // Party Games: 0-3 and 3-10 hours.
    assert!(matches(1.5, "party"));
    assert!(matches(2.9, "party"));
    assert!(matches(3.0, "party"));
    assert!(matches(9.9, "party"));
    assert!(!matches(10.0, "party"));
    // S.O. Games: 10 hours and more (10-20, 20-50, 50-100, 100+).
    assert!(matches(10.0, "so"));
    assert!(matches(35.0, "so"));
    assert!(matches(150.0, "so"));
    // 3-10 hours: Party Games only.
    assert!(matches(6.0, "party"));
    assert!(!matches(6.0, "so"));
    // No HLTB time: neither.
    assert!(!matches_local_multiplayer(&local(None), "party"));
    assert!(!matches_local_multiplayer(&local(None), "so"));
    // A short single-player game is not a party game.
    assert!(!matches_local_multiplayer(
        &game(json!({ "hltb": { "main": 2 } })),
        "party"
    ));
}

#[test]
fn saved_choices_drops_a_choice_this_version_no_longer_has_the_old_1_player() {
    assert_eq!(
        known_local_multiplayer_ids(&ids(&["1", "2", "local-all", "x"])),
        ["2", "local-all"]
    );
    assert_eq!(
        known_local_multiplayer_ids(&ids(&["party", "so"])),
        ["party", "so"]
    );
    assert_eq!(
        known_local_multiplayer_ids(&ids(&["lan-party"])),
        ["lan-party"]
    );
    assert_eq!(local_multiplayer_label("lan-party"), "L.A.N. Party");
    assert_eq!(
        known_local_multiplayer_ids(&ids(&["split-screen", "lan-party"])),
        ["split-screen", "lan-party"]
    );
    assert_eq!(local_multiplayer_label("split-screen"), "Split-screen");
}
