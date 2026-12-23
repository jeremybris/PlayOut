use indexmap::IndexMap;
use playout_shared::types::{CustomFilter, Game};
use serde_json::{json, Value};

use super::custom_filters_follow::follow_custom_filters;

fn game(id: &str, extra: Value) -> Game {
    let mut parts = id.split(':');
    let source = parts.next().unwrap_or_default().to_string();
    let rest: Vec<&str> = parts.collect();
    let mut base = json!({
        "id": id,
        "source": source,
        "externalId": rest.join(":"),
        "platformId": "pc",
        "title": id,
        "sortTitle": "",
        "installed": false,
        "launch": { "kind": "uri", "uri": "x://y" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    });
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    serde_json::from_value(base).expect("a game")
}

fn g(id: &str) -> Game {
    game(id, json!({}))
}

fn pairs(list: &[(&str, &str)]) -> IndexMap<String, String> {
    list.iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn filter(game_ids: &[&str], game_keys: Option<&[(&str, &str)]>) -> CustomFilter {
    CustomFilter {
        id: "cf1".to_string(),
        name: "Mine".to_string(),
        icon: "star".to_string(),
        game_ids: game_ids.iter().map(|s| s.to_string()).collect(),
        game_keys: game_keys.map(pairs),
    }
}

#[test]
fn changes_nothing_for_store_games_that_are_where_they_were() {
    assert!(follow_custom_filters(&[filter(&["steam:1"], None)], &[g("steam:1")], None).is_none());
    assert!(follow_custom_filters(&[], &[g("steam:1")], None).is_none());
}

#[test]
fn moves_a_cards_id_to_where_it_went_a_recompilation_absorbed_into_the_original_game() {
    let moved = pairs(&[("recomp:sm64", "steam:9")]);
    let out = follow_custom_filters(
        &[filter(&["recomp:sm64", "steam:2"], None)],
        &[g("steam:9"), g("steam:2")],
        Some(&moved),
    )
    .expect("changed");
    assert_eq!(out[0].game_ids, vec!["steam:9", "steam:2"]);
}

#[test]
fn keeps_one_id_when_the_card_it_moved_to_is_in_the_filter_already() {
    let moved = pairs(&[("a:1", "steam:9")]);
    let out = follow_custom_filters(
        &[filter(&["a:1", "steam:9"], None)],
        &[g("steam:9")],
        Some(&moved),
    )
    .expect("changed");
    assert_eq!(out[0].game_ids, vec!["steam:9"]);
}

#[test]
fn records_the_key_a_manual_game_or_rom_is_found_again_by_and_not_for_store_games() {
    let manual = game("manual:c:/games/old/doom.exe", json!({ "title": "DOOM" }));
    let out = follow_custom_filters(
        &[filter(&[manual.id.as_str(), "steam:1"], None)],
        &[manual.clone(), g("steam:1")],
        None,
    )
    .expect("changed");
    assert_eq!(
        out[0].game_keys,
        Some(pairs(&[(manual.id.as_str(), "manual|pc|doom")]))
    );
    // Already recorded: nothing to change.
    assert!(follow_custom_filters(&out, &[manual, g("steam:1")], None).is_none());
}

#[test]
fn follows_a_manual_game_whose_exe_moved_its_old_card_gone_a_new_one_with_the_same_title() {
    let old = game("manual:c:/games/old/doom.exe", json!({ "title": "DOOM" }));
    let recorded = follow_custom_filters(&[filter(&[old.id.as_str()], None)], &[old.clone()], None)
        .expect("changed");
    let moved = game("manual:d:/games/doom/doom.exe", json!({ "title": "DOOM" }));
    let out = follow_custom_filters(&recorded[..1], &[moved.clone()], None).expect("changed");
    assert_eq!(out[0].game_ids, vec![moved.id.clone()]);
    assert_eq!(
        out[0].game_keys,
        Some(pairs(&[(moved.id.as_str(), "manual|pc|doom")]))
    );
}

#[test]
fn follows_a_rom_moved_to_another_folder_by_its_file_name() {
    let old = game(
        "rom:snes/old/Zelda.sfc",
        json!({ "platformId": "snes", "title": "Zelda" }),
    );
    let recorded = follow_custom_filters(&[filter(&[old.id.as_str()], None)], &[old.clone()], None)
        .expect("changed");
    let moved = game(
        "rom:snes/new/Zelda.sfc",
        json!({ "platformId": "snes", "title": "Zelda" }),
    );
    let out = follow_custom_filters(&recorded[..1], &[moved.clone()], None).expect("changed");
    assert_eq!(out[0].game_ids, vec![moved.id]);
}

#[test]
fn leaves_a_gone_game_as_it_is_when_several_games_match_its_key_or_none() {
    let old = game("manual:c:/a/doom.exe", json!({ "title": "DOOM" }));
    let recorded = follow_custom_filters(&[filter(&[old.id.as_str()], None)], &[old.clone()], None)
        .expect("changed");
    let two = [
        game("manual:d:/b/doom.exe", json!({ "title": "DOOM" })),
        game("manual:e:/c/doom.exe", json!({ "title": "DOOM" })),
    ];
    assert!(follow_custom_filters(&recorded[..1], &two, None).is_none());
    assert!(follow_custom_filters(&recorded[..1], &[], None).is_none());
}

#[test]
fn drops_the_keys_of_games_taken_out_of_the_filter_the_renderers_remove_leaves_them() {
    let out = follow_custom_filters(
        &[filter(&["steam:1"], Some(&[("manual:x", "manual|pc|x")]))],
        &[g("steam:1")],
        None,
    )
    .expect("changed");
    assert!(out[0].game_keys.is_none());
}
