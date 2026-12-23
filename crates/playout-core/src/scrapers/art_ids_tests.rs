use playout_shared::types::Game;
use serde_json::json;

use super::art_ids::art_ids_of;

/// A minimal ROM library game (test-helpers.ts `fakeGame('rom', externalId)` with `platformId`).
fn rom_game(external_id: &str, platform_id: &str) -> Game {
    serde_json::from_value(json!({
        "id": format!("rom:{external_id}"),
        "source": "rom",
        "externalId": external_id,
        "platformId": platform_id,
        "title": external_id,
        "sortTitle": external_id,
        "installed": false,
        "owned": true,
        "launch": { "kind": "uri", "uri": "about:blank" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-11-02T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": {}
    }))
    .expect("a valid game record")
}

// describe('artIdsOf for ROMs')

#[test]
fn names_the_sub_folder_a_rom_is_sorted_into_and_none_for_a_rom_at_the_top_of_its_system_folder() {
    let nested = art_ids_of(&rom_game("ps2/Favorites 1/Okami (USA).iso", "ps2"));
    assert_eq!(nested.rom_system_id.as_deref(), Some("ps2"));
    assert_eq!(nested.rom_name.as_deref(), Some("Okami (USA)"));
    assert_eq!(nested.rom_rel_dir.as_deref(), Some("Favorites 1"));
    let deeper = art_ids_of(&rom_game("ps2\\A\\B\\Ico.iso", "ps2"));
    assert_eq!(deeper.rom_rel_dir.as_deref(), Some("A/B"));
    let flat = art_ids_of(&rom_game("ps2/Ico.iso", "ps2"));
    assert_eq!(flat.rom_rel_dir, None);
}
