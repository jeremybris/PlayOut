use serde_json::{json, Value};

use crate::recomp::{recomp_achievements_supported, RecompEntry};
use crate::recomp_play::{
    playable_here, recomp_achievements_for, recomp_in_place_of, recomp_only_key, recomp_to_play,
    stale_stand_ins,
};
use crate::types::Game;

/// `GameRecompInfo` as JSON.
fn recomp(installed: &[&str], preferred: &str) -> Value {
    json!({
        "titleKey": "ps4:gravityrush2",
        "count": 2,
        "installed": installed,
        "preferred": preferred,
        "updatedAt": ""
    })
}

/// The original's `recomp(installed)`: 'b' is the chosen version.
fn recomp_b(installed: &[&str]) -> Value {
    recomp(installed, "b")
}

/// A paired host's `remote` (the TS test passed `{ hostId: 'h' }` or `{}`; a whole RemoteGameInfo is needed here).
fn remote() -> Value {
    json!({
        "hostId": "h",
        "hostName": "Host",
        "hostGameId": "g",
        "streamable": true,
        "downloadable": false
    })
}

/// A whole Game as JSON with `patch`'s keys laid over it (the TS test cast a partial object to the type; the fields
/// the functions never read get neutral values here).
fn game_json(base: Value, patch: Value) -> Value {
    let mut game = json!({
        "id": "rom:test",
        "source": "rom",
        "externalId": "test",
        "platformId": "ps4",
        "title": "Test",
        "sortTitle": "test",
        "installed": true,
        "launch": { "kind": "emulator", "systemId": "ps4", "romPath": "C:\\g.iso" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    for layer in [base, patch] {
        if let (Value::Object(game), Value::Object(layer)) = (&mut game, layer) {
            for (key, value) in layer {
                game.insert(key, value);
            }
        }
    }
    game
}

fn to_game(game: Value) -> Game {
    serde_json::from_value(game).expect("a test game")
}

/// The original's `rom(patch)`: an installed ROM game with recompilations 'a' and 'b' installed, 'b' chosen.
fn rom_json(patch: Value) -> Value {
    game_json(
        json!({
            "source": "rom",
            "installed": true,
            "metadata": { "recomp": recomp_b(&["a", "b"]) }
        }),
        patch,
    )
}

fn rom(patch: Value) -> Game {
    to_game(rom_json(patch))
}

fn rom_removed(recomp_id: &str, rom_path: &str) -> Value {
    json!({ "at": "", "recompId": recomp_id, "romPath": rom_path })
}

// describe('playableHere')

#[test]
fn is_installed_or_a_recompilation_stands_in_for_it() {
    assert!(playable_here(&rom(json!({}))));
    assert!(playable_here(&rom(json!({ "installed": false }))));
    assert!(!playable_here(&rom(
        json!({ "installed": false, "metadata": {} })
    )));
}

// describe('recompInPlaceOf')

#[test]
fn is_the_recompilation_its_deleted_disc_image_was_kept_for() {
    assert_eq!(
        recomp_in_place_of(&rom(json!({ "romRemoved": rom_removed("x", "C:\\g.iso") }))),
        Some("x".to_string())
    );
}

#[test]
fn is_the_installed_recompilation_the_chosen_one_first_when_the_game_file_is_gone() {
    assert_eq!(
        recomp_in_place_of(&rom(json!({ "installed": false }))),
        Some("b".to_string())
    );
    assert_eq!(
        recomp_in_place_of(&rom(json!({
            "installed": false,
            "metadata": { "recomp": recomp(&["a"], "b") }
        }))),
        Some("a".to_string())
    );
}

#[test]
fn is_null_while_the_game_file_is_there_without_an_installed_recompilation_or_for_a_hosts_game() {
    assert_eq!(recomp_in_place_of(&rom(json!({}))), None);
    assert_eq!(
        recomp_in_place_of(&rom(json!({
            "installed": false,
            "metadata": { "recomp": recomp_b(&[]) }
        }))),
        None
    );
    assert_eq!(
        recomp_in_place_of(&rom(json!({ "installed": false, "metadata": {} }))),
        None
    );
    assert_eq!(
        recomp_in_place_of(&rom(json!({ "installed": false, "remote": remote() }))),
        None
    );
    assert_eq!(
        recomp_in_place_of(&rom(json!({ "installed": false, "source": "steam" }))),
        None
    );
}

// describe('recompToPlay')

#[test]
fn is_any_installed_recompilation_the_chosen_one_first_even_with_the_game_file_still_there() {
    // The game file is there and a recompilation is installed: Play starts the recompilation.
    assert_eq!(recomp_to_play(&rom(json!({}))), Some("b".to_string()));
    assert_eq!(
        recomp_to_play(&rom(
            json!({ "metadata": { "recomp": recomp(&["a"], "b") } })
        )),
        Some("a".to_string())
    );
    // The one standing in for a deleted image wins.
    assert_eq!(
        recomp_to_play(&rom(json!({
            "romRemoved": rom_removed("a", "x.iso"),
            "metadata": { "recomp": recomp_b(&["a", "b"]) }
        }))),
        Some("a".to_string())
    );
}

#[test]
fn is_nothing_with_no_installed_recompilation_or_for_a_hosts_game() {
    assert_eq!(
        recomp_to_play(&rom(json!({ "metadata": { "recomp": recomp_b(&[]) } }))),
        None
    );
    assert_eq!(recomp_to_play(&rom(json!({ "metadata": {} }))), None);
    assert_eq!(recomp_to_play(&rom(json!({ "remote": remote() }))), None);
}

// describe('staleStandIns')

/// The original's `card(id, patch)`: `{ id, platformId: 'xbox360', ...rom(patch) }`.
fn card_json(id: &str, patch: Value) -> Value {
    game_json(
        rom_json(json!({})),
        game_json_patch(json!({ "id": id, "platformId": "xbox360" }), patch),
    )
}

/// `patch` laid over `base` (both plain objects).
fn game_json_patch(mut base: Value, patch: Value) -> Value {
    if let (Value::Object(base), Value::Object(patch)) = (&mut base, patch) {
        for (key, value) in patch {
            base.insert(key, value);
        }
    }
    base
}

fn card(id: &str, patch: Value) -> Game {
    to_game(card_json(id, patch))
}

fn ids(stale: indexmap::IndexSet<String>) -> Vec<String> {
    stale.into_iter().collect()
}

#[test]
fn leaves_out_an_old_record_standing_in_through_its_recompilation_beside_the_games_copy_on_this_pc()
{
    // SSX: the old extracted-folder record (file gone, recompilations installed) and the disc image found by the scan.
    let old = card("old", json!({ "installed": false }));
    let now = card("now", json!({}));
    assert_eq!(ids(stale_stand_ins(&[old, now])), vec!["old".to_string()]);
}

#[test]
fn keeps_it_when_it_is_the_only_copy_when_the_image_was_deleted_for_the_recompilation_or_on_another_system(
) {
    assert_eq!(
        ids(stale_stand_ins(&[card(
            "only",
            json!({ "installed": false })
        )])),
        Vec::<String>::new()
    );
    let deleted = card(
        "gone",
        json!({ "installed": false, "romRemoved": rom_removed("b", "x.iso") }),
    );
    assert_eq!(
        ids(stale_stand_ins(&[deleted, card("now", json!({}))])),
        Vec::<String>::new()
    );
    let ps3 = to_game(game_json_patch(
        card_json("ps3", json!({ "installed": false })),
        json!({ "platformId": "ps3" }),
    ));
    assert_eq!(
        ids(stale_stand_ins(&[ps3, card("now", json!({}))])),
        Vec::<String>::new()
    );
}

// describe('recompOnlyKey')

#[test]
fn names_a_recompilations_own_card_never_a_hosts_game_or_another_card() {
    // The original passed bare `{ extra }` objects; here they are whole games without recompilations.
    let bare = |patch: Value| to_game(game_json(json!({}), patch));
    assert_eq!(
        recomp_only_key(&bare(json!({ "extra": { "recompOnly": "n64:mm" } }))),
        Some("n64:mm".to_string())
    );
    assert_eq!(
        recomp_only_key(&bare(
            json!({ "extra": { "recompOnly": "n64:mm" }, "remote": remote() })
        )),
        None
    );
    assert_eq!(recomp_only_key(&bare(json!({ "extra": {} }))), None);
    assert_eq!(recomp_only_key(&bare(json!({}))), None);
}

// describe('recompAchievementsFor')

#[test]
fn is_the_recompilation_play_starts_when_playout_reads_its_achievements() {
    let with_ach = |achievements: &[&str]| {
        let mut info = recomp_b(&["a", "b"]);
        info["achievements"] = json!(achievements);
        rom_json(json!({ "metadata": { "recomp": info } }))
    };
    assert_eq!(
        recomp_achievements_for(&to_game(with_ach(&["b"]))),
        Some("b".to_string())
    );
    // Another installed version has them, but Play starts 'b'.
    assert_eq!(recomp_achievements_for(&to_game(with_ach(&["a"]))), None);
    assert_eq!(recomp_achievements_for(&rom(json!({}))), None);
    assert_eq!(
        recomp_achievements_for(&to_game(game_json_patch(
            with_ach(&["b"]),
            json!({ "remote": remote() })
        ))),
        None
    );
}

// describe('recompAchievementsSupported')

/// A catalog entry of `system_id` with the catalog's `rl` facts (the original passed bare `{ systemId, rl }` objects).
fn entry(system_id: &str, rl: Option<Value>) -> RecompEntry {
    let mut entry = json!({
        "id": "github:owner/repo",
        "name": "Recomp",
        "game": "Game",
        "systemId": system_id,
        "console": "Console",
        "host": "github",
        "repo": "owner/repo",
        "repoUrl": "https://github.com/owner/repo",
        "author": "owner",
        "blurb": "",
        "description": "",
        "features": [],
        "tags": [],
        "latestTag": null,
        "released": null,
        "downloadBytes": null,
        "stars": null,
        "downloads": null,
        "license": null,
        "completeness": null,
        "recommended": false,
        "assetPattern": null,
        "exe": null,
        "installer": false,
        "scannedSha256": null,
        "needs": [],
        "setupNotes": [],
        "savePaths": [],
        "iconUrl": null,
        "coverUrl": null,
        "heroUrl": null,
        "archived": false,
        "sources": ["recomplauncher"]
    });
    if let Some(rl) = rl {
        entry["rl"] = rl;
    }
    serde_json::from_value(entry).expect("a test entry")
}

#[test]
fn is_an_xbox_360_recompilation_the_catalog_gives_a_title_id_or_user_data_folder_for() {
    assert!(recomp_achievements_supported(Some(&entry(
        "xbox360",
        Some(json!({ "id": "x", "titleId": "4D5307E6" }))
    ))));
    assert!(recomp_achievements_supported(Some(&entry(
        "xbox360",
        Some(json!({ "id": "x", "achievementsFolder": "{game}" }))
    ))));
    assert!(!recomp_achievements_supported(Some(&entry(
        "xbox360",
        Some(json!({ "id": "x" }))
    ))));
    assert!(!recomp_achievements_supported(Some(&entry(
        "xbox360", None
    ))));
    // The PlayStation and Game Boy Advance recompilations report unlocks another way: not read.
    assert!(!recomp_achievements_supported(Some(&entry(
        "psx",
        Some(json!({ "id": "x", "titleId": "4D5307E6" }))
    ))));
    assert!(!recomp_achievements_supported(None));
}
