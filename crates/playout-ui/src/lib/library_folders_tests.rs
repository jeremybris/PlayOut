use playout_shared::types::Game;
use regex::Regex;
use serde_json::{json, Value};

use super::library_folders::*;
use crate::testing::ui_test;

/// A game with `patch` over the defaults, field by field (the TS `{ ...defaults, ...patch }`).
fn game(id: &str, patch: Value) -> Game {
    let mut fields = json!({
        "id": id,
        "source": "steam",
        "externalId": id,
        "platformId": "steam",
        "title": id,
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{id}") },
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
    });
    for (key, value) in patch.as_object().into_iter().flatten() {
        fields[key.as_str()] = value.clone();
    }
    serde_json::from_value(fields).expect("a game")
}

fn strings(texts: &[&str]) -> Vec<String> {
    texts.iter().map(|text| text.to_string()).collect()
}

// gameFolderOf

#[test]
fn is_a_store_games_library_folder_a_roms_system_folder() {
    let folder = |patch: Value| game_folder_of(&game("game:1", patch));
    assert_eq!(
        folder(json!({
            "installDir": "C:\\Program Files (x86)\\Steam\\steamapps\\common\\Celeste"
        }))
        .as_deref(),
        Some("C:\\Program Files (x86)\\Steam\\steamapps\\common")
    );
    // A PS3 game installed in RPCS3's hard drive: the folder that holds such games.
    assert_eq!(
        folder(json!({
            "source": "rom",
            "externalId": "PS3 HDD/dev_hdd0/game/NPUA80088",
            "romPath": "D:\\Emulation\\Updates and DLC\\PS3\\dev_hdd0\\game\\NPUA80088",
            "extra": { "ps3Hdd": true }
        }))
        .as_deref(),
        Some("D:\\Emulation\\Updates and DLC\\PS3\\dev_hdd0\\game")
    );
    // An Xbox app game: <Game>\Content; its library is XboxGames.
    assert_eq!(
        folder(json!({ "source": "xbox", "installDir": "C:\\XboxGames\\Forza\\Content" }))
            .as_deref(),
        Some("C:\\XboxGames")
    );
    assert_eq!(
        folder(json!({
            "source": "rom",
            "externalId": "xbox360/Halo 3/default.xex",
            "romPath": "D:\\ROMs\\xbox360\\Halo 3\\default.xex"
        }))
        .as_deref(),
        Some("D:\\ROMs\\xbox360")
    );
    assert_eq!(
        folder(json!({
            "source": "rom",
            "externalId": "snes/Mario.sfc",
            "romPath": "D:/ROMs/snes/Mario.sfc"
        }))
        .as_deref(),
        Some("D:/ROMs/snes")
    );
}

#[test]
fn is_nothing_for_a_game_not_on_this_pc_or_in_a_protected_windows_folder() {
    assert_eq!(
        game_folder_of(&game("steam:2", json!({ "installed": false }))),
        None
    );
    // A paired PC's game, by its `remote` as by its id.
    let remote = json!({
        "hostId": "h",
        "hostName": "Host",
        "hostGameId": "1",
        "streamable": true,
        "downloadable": false
    });
    for id in ["remote:h:1", "steam:1"] {
        let game = game(id, json!({ "remote": remote, "installDir": "C:\\A\\B" }));
        assert_eq!(game_folder_of(&game), None, "{id}");
    }
    assert_eq!(
        game_folder_of(&game("remote:h:1", json!({ "installDir": "C:\\A\\B" }))),
        None
    );
    assert_eq!(
        game_folder_of(&game(
            "xbox:2",
            json!({
                "source": "xbox",
                "installDir": "C:\\Program Files\\WindowsApps\\Game_1.0_x64__abc"
            })
        )),
        None
    );
}

// filterFolders

/// The most games first, and a picked system's empty folder.
#[test]
fn opens_each_stores_and_systems_folder_once() {
    let games = [
        game(
            "steam:1",
            json!({ "installDir": "C:\\Steam\\steamapps\\common\\A" }),
        ),
        game(
            "steam:2",
            json!({ "installDir": "c:\\steam\\steamapps\\common\\B" }),
        ),
        game(
            "xbox:1",
            json!({ "source": "xbox", "installDir": "C:\\XboxGames\\X\\Content" }),
        ),
        game(
            "rom:1",
            json!({
                "source": "rom",
                "externalId": "xbox/Halo.iso",
                "romPath": "D:\\ROMs\\xbox\\Halo.iso"
            }),
        ),
    ];
    assert_eq!(
        filter_folders(&games, &strings(&["xbox", "gc"]), Some("D:\\ROMs\\")),
        FilterFolders {
            // Steam's folder holds two games; the picked GameCube system has none yet: last.
            folders: strings(&[
                "C:\\Steam\\steamapps\\common",
                "C:\\XboxGames",
                "D:\\ROMs\\xbox",
                "D:\\ROMs\\gc"
            ]),
            more: 0
        }
    );
}

#[test]
fn opens_at_most_max_folders_folders_and_counts_the_rest() {
    let games: Vec<Game> = (0..13)
        .map(|i| {
            game(
                &format!("m:{i}"),
                json!({ "source": "manual", "installDir": format!("C:\\Games{i}\\Game") }),
            )
        })
        .collect();
    let FilterFolders { folders, more } = filter_folders(&games, &[], None);
    assert_eq!(folders.len(), MAX_FOLDERS);
    assert_eq!(more, 3);
}

// missingFoldersMessage

const ROMS_ROOT: Option<&str> = Some("C:\\Emulation\\roms");

fn steam() -> Game {
    game(
        "steam:1",
        json!({ "installDir": "D:\\SteamLibrary\\steamapps\\common\\A" }),
    )
}

fn old_rom() -> Game {
    game(
        "rom:1",
        json!({
            "source": "rom",
            "externalId": "snes/Mario.sfc",
            "romPath": "E:\\Old ROMs\\snes\\Mario.sfc"
        }),
    )
}

#[test]
fn gives_a_stores_missing_folder_no_emulation_folder_advice() {
    ui_test(async {
        let text = missing_folders_message(
            &strings(&["D:\\SteamLibrary\\steamapps\\common"]),
            &[steam()],
            ROMS_ROOT,
        );
        assert!(
            text.starts_with("D:\\SteamLibrary\\steamapps\\common not found."),
            "{text}"
        );
        assert!(!text.contains("Emulation folder"), "{text}");
        assert!(text.contains("store or launcher"), "{text}");
    });
}

/// In the ROM folder, or a ROM game's own.
#[test]
fn points_missing_rom_folders_at_the_emulation_folder() {
    ui_test(async {
        for missing in ["c:/emulation/roms/gc", "E:\\Old ROMs\\snes"] {
            let text =
                missing_folders_message(&strings(&[missing]), &[steam(), old_rom()], ROMS_ROOT);
            assert!(text.contains("choose the Emulation folder"), "{text}");
            assert!(!text.contains("store or launcher"), "{text}");
        }
        // Both kinds missing: both pieces of advice, and the count of the others.
        let both = missing_folders_message(
            &strings(&[
                "C:\\Emulation\\roms\\snes",
                "D:\\SteamLibrary\\steamapps\\common",
            ]),
            &[steam()],
            ROMS_ROOT,
        );
        assert!(
            both.starts_with("C:\\Emulation\\roms\\snes and 1 more not found."),
            "{both}"
        );
        let both_kinds = Regex::new("Emulation folder.*store or launcher").unwrap();
        assert!(both_kinds.is_match(&both), "{both}");
        // A folder merely starting with the ROM folder's name is not in it.
        let beside = missing_folders_message(&strings(&["C:\\Emulation\\roms2"]), &[], ROMS_ROOT);
        assert!(!beside.contains("Emulation folder"), "{beside}");
    });
}
