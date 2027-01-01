use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::convert::{
    conversions_for_game, GameConversion, GameConversionGame, GameConversionSystem,
};

#[derive(Deserialize)]
struct SystemsFile {
    systems: Vec<GameConversionSystem>,
}

// The real system definitions (what the UI's system list carries).
static SYSTEMS: LazyLock<Vec<GameConversionSystem>> = LazyLock::new(|| {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../resources/systems/systems.json"
    ));
    serde_json::from_str::<SystemsFile>(text)
        .expect("resources/systems/systems.json parses")
        .systems
});

fn system(id: &str) -> &'static GameConversionSystem {
    SYSTEMS
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no system {id}"))
}

fn rom(platform_id: &str, rom_path: &str, extra: Option<Value>) -> GameConversionGame {
    GameConversionGame {
        source: "rom".to_string(),
        platform_id: platform_id.to_string(),
        installed: true,
        rom_path: Some(rom_path.to_string()),
        rom_removed: false,
        remote: false,
        extra: extra.map(|extra| {
            extra
                .as_object()
                .expect("extra is an object")
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<IndexMap<String, Value>>()
        }),
    }
}

fn conversions(game: &GameConversionGame) -> Vec<GameConversion> {
    conversions_for_game(game, Some(system(&game.platform_id)))
}

fn labels(game: &GameConversionGame) -> Vec<String> {
    conversions(game)
        .iter()
        .map(|c| format!("{}->{}", c.from.label, c.to.label))
        .collect()
}

#[test]
fn offers_the_game_platforms_conversions_from_its_own_format_only() {
    let chd = labels(&rom("ps2", "D:/ROMs/ps2/SSX (USA).chd", None));
    assert!(chd.contains(&"CHD->ISO".to_string()));
    assert!(chd.iter().all(|l| l.starts_with("CHD")));
    assert!(labels(&rom("psx", "D:/ROMs/psx/Game.cue", None)).contains(&"CUE/BIN->CHD".to_string()));
    // Game Format Converter 2.1.1's ROM tools: a cartridge ROM offers its own format's others.
    assert_eq!(
        labels(&rom("snes", "D:/ROMs/snes/Mario.sfc", None)),
        vec!["SFC->SMC (copier header)"]
    );
    assert_eq!(
        labels(&rom("n64", "D:/ROMs/n64/Mario.z64", None)),
        vec![
            "Z64 (big-endian)->V64 (byte-swapped)",
            "Z64 (big-endian)->N64 (little-endian)"
        ]
    );
    assert_eq!(
        labels(&rom("genesis", "D:/ROMs/genesis/Sonic.smd", None)),
        vec!["SMD (interleaved)->MD"]
    );
    assert_eq!(
        labels(&rom("nds", "D:/ROMs/nds/Mario.nds", None)),
        vec![
            "NDS (full size)->NDS (trimmed)",
            "NDS (trimmed)->NDS (full size)"
        ]
    );
}

#[test]
fn never_offers_games_on_demand_to_iso_for_an_xbox_360_game_folder() {
    let game = rom(
        "xbox360",
        "D:/ROMs/xbox360/Halo 3/default.xex",
        Some(json!({ "gameFolder": "D:/ROMs/xbox360/Halo 3" })),
    );
    assert!(!labels(&game)
        .iter()
        .any(|l| l.starts_with("Games on Demand")));
}

#[test]
fn lists_every_conversion_from_the_games_format_flagging_results_its_system_does_not_play() {
    let x360 = conversions(&rom("xbox360", "D:/ROMs/xbox360/Halo 3.iso", None));
    let by =
        |to: &str| -> Option<bool> { x360.iter().find(|c| c.to.label == to).map(|c| c.playable) };
    // ISO to XISO, ZAR, Game Folder and CHD: all listed.
    let results: Vec<&str> = x360.iter().map(|c| c.to.label.as_str()).collect();
    for expected in ["XISO (trimmed)", "ZAR", "Game Folder", "CHD"] {
        assert!(results.contains(&expected), "{expected}");
    }
    // Xbox 360 plays ISO / ZAR and an extracted folder (its default.xex), not CHD.
    assert_eq!(
        [by("ZAR"), by("Game Folder"), by("CHD")],
        [Some(true), Some(true), Some(false)]
    );
    assert_eq!(
        conversions(&rom("psx", "D:/ROMs/psx/Game.cue", None))
            .iter()
            .find(|c| c.to.label.contains("VCD"))
            .map(|c| c.playable),
        Some(false)
    );
    // A folder is a game only where the ROM scan lists one: a PS3 JB folder is, a Switch 2 folder is not.
    assert_eq!(
        conversions(&rom("ps3", "D:/ROMs/ps3/Game.iso", None))
            .iter()
            .find(|c| c.to.label == "JB Folder")
            .map(|c| c.playable),
        Some(true)
    );
    let nup = conversions(&rom("switch2", "D:/ROMs/switch2/Game.nup", None));
    assert_eq!(
        nup.iter()
            .map(|c| (c.to.label.as_str(), c.playable))
            .collect::<Vec<_>>(),
        vec![("Game Folder", false)]
    );
}

#[test]
fn keeps_directions_that_keep_the_original_a_ps4_package_unpacked_beside_it() {
    let pkg = conversions(&rom("ps4", "D:/ROMs/ps4/Game.pkg", None));
    assert_eq!(
        pkg.iter()
            .map(|c| (c.to.label.as_str(), c.path.as_str()))
            .collect::<Vec<_>>(),
        vec![("Game Folder", "D:/ROMs/ps4/Game.pkg")]
    );
    // A PS4 dump is a folder: no file format of it applies.
    assert!(conversions(&rom(
        "ps4",
        "D:/ROMs/ps4/GR2/eboot.bin",
        Some(json!({ "gameFolder": "D:/ROMs/ps4/GR2" }))
    ))
    .is_empty());
}

#[test]
fn no_trim_for_an_image_already_trimmed() {
    assert!(
        !labels(&rom("xbox360", "D:/ROMs/xbox360/Halo 3.xiso.iso", None))
            .iter()
            .any(|l| l.contains("XISO"))
    );
}

#[test]
fn one_entry_per_result_psp_cso_reads_back_to_iso_once() {
    assert_eq!(
        labels(&rom("psp", "D:/ROMs/psp/Game.cso", None))
            .iter()
            .filter(|l| l.ends_with("->ISO"))
            .count(),
        1
    );
}

#[test]
fn a_ps3_disc_folder_becomes_an_iso_a_psn_folder_a_package_and_an_unknown_folder_neither() {
    let folder = |kind: Option<&str>| -> Vec<String> {
        let mut extra = json!({ "directory": true });
        if let Some(kind) = kind {
            extra["ps3Kind"] = json!(kind);
        }
        labels(&rom("ps3", "D:/ROMs/ps3/Game.ps3", Some(extra)))
    };
    assert!(folder(Some("disc")).iter().any(|l| l.ends_with("->ISO")));
    assert!(!folder(Some("disc")).iter().any(|l| l.ends_with("->PKG")));
    assert!(!folder(Some("psn")).iter().any(|l| l.ends_with("->ISO")));
    assert!(folder(None).is_empty());
    // One installed in RPCS3's hard drive stays as it is.
    let installed = json!({ "directory": true, "ps3Kind": "psn", "ps3Hdd": true });
    assert!(labels(&rom("ps3", "D:/dev_hdd0/game/NPUA80088", Some(installed))).is_empty());
}

#[test]
fn converts_mega_cd_japanese_saturn_and_turbografx_cd_games_as_sega_cd_saturn_and_pc_engine_cd() {
    for id in ["megacd", "saturnjp", "tg-cd"] {
        assert!(
            !conversions(&rom(id, &format!("D:/ROMs/{id}/Game.cue"), None)).is_empty(),
            "{id}"
        );
    }
}

#[test]
fn nothing_without_the_system_yet_or_for_a_game_that_is_not_a_rom_on_this_pc() {
    let iso = rom("ps2", "D:/x.iso", None);
    assert!(conversions_for_game(&iso, None).is_empty());
    let ps2 = Some(system("ps2"));
    // The game itself converts: the cases below are refused for what each changes.
    assert!(!conversions_for_game(&iso, ps2).is_empty());
    assert!(conversions_for_game(
        &GameConversionGame {
            installed: false,
            ..iso.clone()
        },
        ps2
    )
    .is_empty());
    assert!(conversions_for_game(
        &GameConversionGame {
            remote: true,
            ..iso.clone()
        },
        ps2
    )
    .is_empty());
    assert!(conversions_for_game(
        &GameConversionGame {
            rom_removed: true,
            ..iso.clone()
        },
        ps2
    )
    .is_empty());
    assert!(conversions_for_game(
        &GameConversionGame {
            source: "steam".to_string(),
            ..iso.clone()
        },
        ps2
    )
    .is_empty());
}
