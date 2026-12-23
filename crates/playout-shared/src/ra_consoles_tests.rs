use serde_json::{json, Value};

use crate::ra_consoles::{
    known_without_retro_achievements, ra_console_for, ra_hash_trusted, RA_NONE,
};
use crate::types::Game;

/// What the original test's `over` argument carried.
#[derive(Default)]
struct Over {
    /// `{ unlocked, total }`.
    achievements: Option<(i64, i64)>,
    ra: Option<&'static str>,
    /// `romRemoved.recompId`.
    rom_removed: Option<&'static str>,
}

/// A ROM game of `platform_id` (the TS test passed a bare `{ platformId, metadata }`; a whole Game is needed here, so
/// the other fields get neutral values).
fn rom(platform_id: &str, over: Over) -> Game {
    let mut metadata = serde_json::Map::new();
    if let Some((unlocked, total)) = over.achievements {
        metadata.insert(
            "achievements".into(),
            json!({ "unlocked": unlocked, "total": total, "updatedAt": "" }),
        );
    }
    if let Some(ra) = over.ra {
        metadata.insert("sources".into(), json!({ "retroachievements": ra }));
    }
    let mut game = json!({
        "id": format!("rom:{platform_id}:test"),
        "source": "rom",
        "externalId": "test",
        "platformId": platform_id,
        "title": "Test",
        "sortTitle": "test",
        "installed": true,
        "launch": { "kind": "emulator", "systemId": platform_id, "romPath": "C:\\g.rom" },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "",
        "metadata": Value::Object(metadata),
        "media": {},
        "metadataStatus": "none",
        "user": {}
    });
    if let Some(recomp_id) = over.rom_removed {
        game["romRemoved"] = json!({ "at": "", "recompId": recomp_id, "romPath": "C:\\g.rom" });
    }
    serde_json::from_value(game).expect("a test game")
}

fn plain(platform_id: &str) -> Game {
    rom(platform_id, Over::default())
}

// describe('knownWithoutRetroAchievements')

#[test]
fn a_system_retroachievements_has_none_for_a_recompilations_ps3_xbox_360_game_known_signed_in_or_not(
) {
    assert_eq!(ra_console_for("ps3"), None);
    assert!(known_without_retro_achievements(&plain("ps3")));
    assert!(known_without_retro_achievements(&plain("xbox360")));
    assert!(known_without_retro_achievements(&plain("switch")));
}

#[test]
fn a_covered_system_known_only_once_the_sync_marked_the_game_as_without_achievements() {
    assert!(!known_without_retro_achievements(&plain("snes")));
    assert!(!known_without_retro_achievements(&rom(
        "snes",
        Over {
            ra: Some("1234"),
            ..Over::default()
        }
    )));
    assert!(known_without_retro_achievements(&rom(
        "snes",
        Over {
            ra: Some(RA_NONE),
            ..Over::default()
        }
    )));
    assert!(!known_without_retro_achievements(&rom(
        "n64",
        Over {
            achievements: Some((0, 40)),
            ..Over::default()
        }
    )));
    // Regional folders and variants count as their console.
    assert!(!known_without_retro_achievements(&plain("megadrivejp")));
    assert!(!known_without_retro_achievements(&plain("sgb")));
    assert!(!known_without_retro_achievements(&plain("amstradcpc")));
}

#[test]
fn a_recompilation_standing_in_for_its_deleted_disc_image_the_port_is_played_retroachievements_cannot_track_it(
) {
    assert!(known_without_retro_achievements(&rom(
        "n64",
        Over {
            rom_removed: Some("zelda64"),
            ..Over::default()
        }
    )));
}

#[test]
fn counts_always_win_a_hosts_game() {
    assert!(!known_without_retro_achievements(&rom(
        "ps3",
        Over {
            achievements: Some((1, 2)),
            ..Over::default()
        }
    )));
}

// describe('raHashTrusted')

#[test]
fn trusts_the_hashing_of_the_systems_ra_hash_knows_not_of_the_ones_added_without_rules() {
    assert!(ra_hash_trusted("snes"));
    assert!(ra_hash_trusted("n64"));
    assert!(!ra_hash_trusted("apple2"));
    assert!(!ra_hash_trusted("n64dd"));
    assert!(!ra_hash_trusted("arduboy"));
    assert!(!ra_hash_trusted("ps3"));
}
