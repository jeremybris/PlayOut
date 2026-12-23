// Port of src/main/streaming/texture-packs.test.ts.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::rom_transfer::{rom_target, RomArea};
use super::texture_packs::{
    game_id_kind_of, is_texture_folder_of, is_texture_pack_transfer_path, texture_pack_files,
    texture_packs_dir, TexturePackFile, TEXTURE_AREA,
};
use crate::emulation::disc_id::GameIdKind;

fn put(path: PathBuf, data: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// `dir` and a '/'-separated path below it.
fn at(dir: &Path, rel: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    path.extend(rel.split('/'));
    path
}

/// `fs.symlink(target, link, 'junction')`: a junction on Windows (no privilege needed), a symlink elsewhere.
fn make_junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).unwrap();
    }
}

async fn paths(tex: &Path, system: &str, id: &str) -> Vec<String> {
    let mut paths: Vec<String> = texture_pack_files(tex, system, &[id])
        .await
        .into_iter()
        .map(|f| f.path)
        .collect();
    paths.sort();
    paths
}

// --- texture pack folders ---

#[test]
fn folders_match_a_folder_named_after_the_id_however_it_is_written_never_a_longer_id_or_a_title() {
    let ids = ["SLUS-20777"];
    for name in [
        "SLUS-20777",
        "SLUS_20777",
        "slus20777",
        "SLUS-20777 HD",
        "SLUS-20777 - God of War",
    ] {
        assert!(
            is_texture_folder_of(name, &ids, GameIdKind::Serial),
            "{name}"
        );
    }
    for name in [
        "SLUS-207771",
        "SLUS-20778",
        "God of War",
        "SLUS",
        "XSLUS-20777",
    ] {
        assert!(
            !is_texture_folder_of(name, &ids, GameIdKind::Serial),
            "{name}"
        );
    }
    // A short candidate never matches.
    assert!(!is_texture_folder_of(
        "SLUS2",
        &["SLUS2"],
        GameIdKind::Serial
    ));
}

#[test]
fn folders_dolphin_the_game_id_or_its_three_letter_prefix_exactly() {
    let matches = |name: &str, id: &str| is_texture_folder_of(name, &[id], GameIdKind::Gamecube);
    assert!(matches("GALE01", "GALE01"));
    assert!(matches("GAL", "GALE01"));
    assert!(matches("GALE01 HD Pack", "GALE01"));
    assert!(!matches("GA", "GALE01"));
    assert!(!matches("GALP01", "GALE01"));
    assert!(!matches("GAL", "GAL"));
}

#[test]
fn folders_title_ids_not_followed_by_another_hex_digit() {
    let ids = ["00040000000EE000"];
    assert!(is_texture_folder_of(
        "00040000000EE000",
        &ids,
        GameIdKind::N3ds
    ));
    assert!(is_texture_folder_of(
        "00040000000ee000 HD",
        &ids,
        GameIdKind::N3ds
    ));
    assert!(!is_texture_folder_of(
        "00040000000EE000A",
        &ids,
        GameIdKind::N3ds
    ));
}

#[test]
fn folders_systems_map_to_their_emulator_folders() {
    assert_eq!(game_id_kind_of("ps2"), Some(GameIdKind::Serial));
    assert_eq!(game_id_kind_of("psx"), Some(GameIdKind::Serial));
    assert_eq!(game_id_kind_of("psp"), Some(GameIdKind::Serial));
    assert_eq!(game_id_kind_of("wii"), Some(GameIdKind::Gamecube));
    assert_eq!(game_id_kind_of("n3ds"), Some(GameIdKind::N3ds));
    assert_eq!(game_id_kind_of("dreamcast"), Some(GameIdKind::Dreamcast));
    assert_eq!(game_id_kind_of("snes"), None);
}

// --- texture pack paths on the wire ---

#[test]
fn wire_paths_take_emulator_parent_folder_file_of_a_known_emulator_only() {
    let takes = |segments: &[&str]| is_texture_pack_transfer_path(segments);
    assert!(takes(&["pcsx2", "SLUS-20777", "replacements", "a.png"]));
    assert!(takes(&["PCSX2", "SLUS-20777", "a.png"]));
    assert!(takes(&["azahar", "textures", "00040000000EE000", "a.png"]));
    assert!(!takes(&["azahar", "00040000000EE000", "a.png"]));
    assert!(!takes(&["pcsx2", "SLUS-20777"]));
    assert!(!takes(&["pcsx2", "a.png"]));
    assert!(!takes(&["unknown", "SLUS-20777", "a.png"]));
    assert!(!takes(&[]));
}

#[test]
fn wire_paths_land_in_this_pcs_texturepacks_anything_else_is_refused() {
    let temp = tempfile::tempdir().unwrap();
    let emu = temp.path();
    let areas = [RomArea {
        name: TEXTURE_AREA.to_string(),
        dir: texture_packs_dir(emu),
        allows: Some(Arc::new(|segments: &[String]| {
            is_texture_pack_transfer_path(segments)
        })),
        ..Default::default()
    }];
    let roms = emu.join("roms");
    assert_eq!(
        rom_target(
            &roms,
            "Texture Packs/pcsx2/SLUS-20777/replacements/a.png",
            &areas
        ),
        Some(at(emu, "texturepacks/pcsx2/SLUS-20777/replacements/a.png"))
    );
    assert_eq!(
        rom_target(&roms, "texture packs/dolphin/GALE01/b.png", &areas),
        Some(at(emu, "texturepacks/dolphin/GALE01/b.png"))
    );
    assert_eq!(
        rom_target(&roms, "Texture Packs/other/SLUS-20777/a.png", &areas),
        None
    );
    assert_eq!(
        rom_target(&roms, "Texture Packs/pcsx2/../../bios/x", &areas),
        None
    );
    assert_eq!(rom_target(&roms, "Texture Packs/pcsx2/a.png", &areas), None);
    // Without the area (an older PlayOut) the same path would be inside the ROM folder: the host never sends it then.
    assert_eq!(
        rom_target(&roms, "Texture Packs/pcsx2/SLUS-20777/a.png", &[]),
        Some(at(&roms, "Texture Packs/pcsx2/SLUS-20777/a.png"))
    );
}

// --- a game's texture pack files ---

#[tokio::test]
async fn files_lists_every_file_of_its_folders_in_the_emulators_of_its_system_links_not_followed() {
    let temp = tempfile::tempdir().unwrap();
    let emu = temp.path();
    let tex = texture_packs_dir(emu);
    put(at(&tex, "pcsx2/SLUS-20777/replacements/a.png"), "aaa");
    put(at(&tex, "pcsx2/SLUS-20777/replacements/deep/b.dds"), "bb");
    put(at(&tex, "pcsx2/SLUS_20777 HD/c.png"), "c");
    put(at(&tex, "pcsx2/SLUS-11111/other.png"), "x");
    put(at(&tex, "pcsx2/loose.png"), "x");
    // Another emulator's folder with the same name: not the PS2's.
    put(at(&tex, "duckstation/SLUS-20777/psx.png"), "x");
    // A link inside a pack (and a linked pack) is skipped.
    let outside = emu.join("outside");
    put(outside.join("secret.txt"), "x");
    make_junction(&outside, &at(&tex, "pcsx2/SLUS-20777/link"));
    make_junction(&outside, &at(&tex, "pcsx2/SLUS-20777 linked"));

    let mut files = texture_pack_files(&tex, "ps2", &["SLUS-20777"]).await;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let file = |path: &str, size: i64| TexturePackFile {
        path: path.to_string(),
        size,
    };
    // In code point order ('-' before '_'), where the TS sorted with localeCompare.
    assert_eq!(
        files,
        [
            file("pcsx2/SLUS-20777/replacements/a.png", 3),
            file("pcsx2/SLUS-20777/replacements/deep/b.dds", 2),
            file("pcsx2/SLUS_20777 HD/c.png", 1),
        ]
    );
    assert_eq!(texture_pack_files::<&str>(&tex, "ps2", &[]).await, []);
    assert_eq!(texture_pack_files(&tex, "snes", &["SLUS-20777"]).await, []);
    assert_eq!(
        texture_pack_files(emu.join("none"), "ps2", &["SLUS-20777"]).await,
        []
    );
}

#[tokio::test]
async fn files_dolphin_by_game_id_and_prefix_azahar_under_textures() {
    let temp = tempfile::tempdir().unwrap();
    let tex = texture_packs_dir(temp.path());
    put(at(&tex, "dolphin/GALE01/a.png"), "x");
    put(at(&tex, "dolphin/GAL/b.png"), "x");
    put(at(&tex, "dolphin/GALP01/c.png"), "x");
    put(at(&tex, "azahar/textures/00040000000EE000/d.png"), "x");
    put(at(&tex, "azahar/mods/00040000000EE000/e.bin"), "x");
    assert_eq!(
        paths(&tex, "gc", "GALE01").await,
        ["dolphin/GAL/b.png", "dolphin/GALE01/a.png"]
    );
    assert_eq!(
        paths(&tex, "n3ds", "00040000000EE000").await,
        ["azahar/textures/00040000000EE000/d.png"]
    );
}

#[tokio::test]
async fn files_leaves_the_emulators_own_dump_folders_at_the_top_of_a_games_folder_out() {
    let temp = tempfile::tempdir().unwrap();
    let tex = texture_packs_dir(temp.path());
    put(at(&tex, "pcsx2/SLUS-20777/replacements/a.png"), "x");
    put(at(&tex, "pcsx2/SLUS-20777/Dumps/dumped.png"), "x");
    // Deeper down a folder of that name is part of the pack.
    put(
        at(&tex, "pcsx2/SLUS-20777/replacements/dumps/kept.png"),
        "x",
    );
    put(at(&tex, "duckstation/SLUS-00594/dumps/d.png"), "x");
    put(at(&tex, "duckstation/SLUS-00594/e.png"), "x");
    put(at(&tex, "ppsspp/ULUS10336/NEW/n.png"), "x");
    put(at(&tex, "ppsspp/ULUS10336/textures.ini"), "x");
    // Another emulator's skip name means nothing here.
    put(at(&tex, "ppsspp/ULUS10336/dumps/k.png"), "x");
    assert_eq!(
        paths(&tex, "ps2", "SLUS-20777").await,
        [
            "pcsx2/SLUS-20777/replacements/a.png",
            "pcsx2/SLUS-20777/replacements/dumps/kept.png"
        ]
    );
    assert_eq!(
        paths(&tex, "psx", "SLUS-00594").await,
        ["duckstation/SLUS-00594/e.png"]
    );
    assert_eq!(
        paths(&tex, "psp", "ULUS-10336").await,
        [
            "ppsspp/ULUS10336/dumps/k.png",
            "ppsspp/ULUS10336/textures.ini"
        ]
    );
}
