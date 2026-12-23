// Port of src/main/emulation/generated-folders.test.ts

use std::collections::HashSet;
use std::path::{Path, PathBuf, MAIN_SEPARATOR};

use regex::Regex;

use super::emulation_folders::{EMUDECK_ROM_SYSTEMS, EMULATION_FOLDERS};
use super::generated_folders::{
    generate_folders, generated_folder_path, generated_folder_plan, GeneratedFolderKind,
    GeneratedFolders,
};
use super::systems::load_system_catalog;

fn systems() -> Vec<String> {
    vec!["nes".to_string(), "snes".to_string(), "psx".to_string()]
}

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-generated-folders-")
        .tempdir()
        .expect("temp dir")
}

/// `join(...sub.split('/'))`.
fn j(sub: &str) -> String {
    sub.replace('/', &MAIN_SEPARATOR.to_string())
}

fn is_dir(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|s| s.is_dir())
}

/// `(await readdir(path)).sort()`.
fn readdir_sorted(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .expect("readable folder")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn sorted(names: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    out.sort();
    out
}

const TOP_FOLDERS: &[&str] = &[
    "bios",
    "hdpacks",
    "PC Saves",
    "Recompilations Saves",
    "roms",
    "saves",
    "storage",
    "texturepacks",
    "tools",
    "Updates and DLC",
];

// --- generatedFolderPlan ---------------------------------------------------------------------------------------

#[test]
fn gives_the_roms_folder_one_folder_per_es_de_system() {
    assert_eq!(
        generated_folder_plan(GeneratedFolderKind::Roms, &systems()),
        vec!["nes", "snes", "psx"]
    );
}

#[test]
fn gives_the_emulation_folder_emu_decks_top_folders_and_their_subfolders() {
    let plan = generated_folder_plan(GeneratedFolderKind::Emulation, &systems());
    let mut top: Vec<String> = plan
        .iter()
        .filter(|p| !p.contains('\\') && !p.contains('/'))
        .cloned()
        .collect();
    top.sort();
    assert_eq!(top, sorted(TOP_FOLDERS));
    for sub in [
        "bios/Mupen64plus/cache",
        "saves/retroarch/saves",
        "saves/retroarch/states",
        "saves/dolphin/GC",
        "storage/downloaded_media",
        "storage/es-de/gamelists",
        "tools/launchers/esde",
        "roms/snes",
        "roms/ps4/shortcuts",
        "roms/xbox360/xbla",
        "Updates and DLC/Switch",
        "Updates and DLC/Xbox360",
        "Updates and DLC/PS3/dev_hdd0/game",
        "Updates and DLC/PS3/dev_hdd0/home/00000001",
    ] {
        assert!(plan.contains(&j(sub)), "{sub}");
    }
    assert_eq!(plan.iter().collect::<HashSet<_>>().len(), plan.len());
}

#[test]
fn gives_roms_every_es_de_system_plus_the_extra_ones_of_emu_deck() {
    let plan = generated_folder_plan(
        GeneratedFolderKind::Emulation,
        &["windows".to_string(), "snes".to_string()],
    );
    assert!(plan.contains(&j("roms/windows")));
    for id in EMUDECK_ROM_SYSTEMS.iter() {
        assert!(plan.contains(&j(&format!("roms/{id}"))), "{id}");
    }
    assert_eq!(plan.iter().filter(|p| **p == j("roms/snes")).count(), 1);
}

#[test]
fn lists_every_parent_before_its_children_and_names_folders_plainly() {
    let plain = Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_./-]*$").unwrap();
    let folders: Vec<String> = EMULATION_FOLDERS.iter().map(|f| f.to_string()).collect();
    for path in &folders {
        let parts: Vec<&str> = path.split('/').collect();
        let parent = parts[..parts.len() - 1].join("/");
        if !parent.is_empty() {
            assert!(folders.contains(&parent), "{path}");
        }
        assert!(plain.is_match(path), "{path}");
    }
}

#[test]
fn covers_every_system_of_play_outs_es_de_catalog() {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("resources")
        .join("systems")
        .join("systems.json");
    let catalog = load_system_catalog(&file).expect("the bundled systems.json loads");
    let ids: Vec<String> = catalog.systems.iter().map(|s| s.id.clone()).collect();
    assert_eq!(
        generated_folder_plan(GeneratedFolderKind::Roms, &ids).len(),
        ids.len()
    );
    let plan = generated_folder_plan(GeneratedFolderKind::Emulation, &ids);
    for id in &ids {
        assert!(plan.contains(&j(&format!("roms/{id}"))), "{id}");
    }
    assert!(plan.contains(&j("roms/switch2")));
    assert!(plan.contains(&j("roms/ps5")));
}

// --- generatedFolderPath ---------------------------------------------------------------------------------------

#[test]
fn makes_a_roms_emulation_folder_in_the_picked_folder_or_uses_a_picked_folder_already_named_so() {
    let d = |parts: &[&str]| -> PathBuf { parts.iter().collect() };
    assert_eq!(
        generated_folder_path(GeneratedFolderKind::Roms, d(&["D:", "Games"])),
        d(&["D:", "Games", "roms"])
    );
    assert_eq!(
        generated_folder_path(GeneratedFolderKind::Roms, d(&["D:", "Games", "ROMS"])),
        d(&["D:", "Games", "ROMS"])
    );
    assert_eq!(
        generated_folder_path(GeneratedFolderKind::Emulation, d(&["D:", "Games"])),
        d(&["D:", "Games", "Emulation"])
    );
    assert_eq!(
        generated_folder_path(GeneratedFolderKind::Emulation, d(&["D:", "emulation"])),
        d(&["D:", "emulation"])
    );
}

// --- generateFolders -------------------------------------------------------------------------------------------

#[tokio::test]
async fn creates_the_roms_folder_and_its_system_folders() {
    let dir = temp();
    let result = generate_folders(GeneratedFolderKind::Roms, dir.path(), &systems())
        .await
        .unwrap();
    assert_eq!(
        result,
        GeneratedFolders {
            path: dir.path().join("roms"),
            created: 4,
            existing: 0
        }
    );
    assert_eq!(
        readdir_sorted(&dir.path().join("roms")),
        vec!["nes", "psx", "snes"]
    );
}

#[tokio::test]
async fn creates_the_emulation_folder_structure() {
    let dir = temp();
    let result = generate_folders(GeneratedFolderKind::Emulation, dir.path(), &systems())
        .await
        .unwrap();
    let root = dir.path().join("Emulation");
    assert_eq!(result.path, root);
    assert_eq!(
        result.created as usize,
        1 + generated_folder_plan(GeneratedFolderKind::Emulation, &systems()).len()
    );
    assert_eq!(readdir_sorted(&root), sorted(TOP_FOLDERS));
    assert!(is_dir(&root.join("saves").join("retroarch").join("states")));
    assert!(is_dir(&root.join("roms").join("psx")));
    assert_eq!(
        readdir_sorted(&root.join("Updates and DLC")),
        sorted(&["PS3", "Switch", "Xbox360"])
    );
    assert!(is_dir(
        &root
            .join("Updates and DLC")
            .join("PS3")
            .join("dev_hdd0")
            .join("game")
    ));
    assert!(!is_dir(&root.join("roms").join("PS3 HDD")));
}

#[tokio::test]
async fn keeps_what_is_already_there_and_only_adds_what_is_missing() {
    let dir = temp();
    std::fs::create_dir_all(dir.path().join("roms").join("snes")).unwrap();
    let rom = dir.path().join("roms").join("snes").join("game.sfc");
    std::fs::write(&rom, "rom").unwrap();
    let first = generate_folders(GeneratedFolderKind::Roms, dir.path(), &systems())
        .await
        .unwrap();
    assert_eq!(
        first,
        GeneratedFolders {
            path: dir.path().join("roms"),
            created: 2,
            existing: 2
        }
    );
    assert_eq!(std::fs::read_to_string(&rom).unwrap(), "rom");
    let again = generate_folders(GeneratedFolderKind::Roms, dir.path(), &systems())
        .await
        .unwrap();
    assert_eq!(
        again,
        GeneratedFolders {
            path: dir.path().join("roms"),
            created: 0,
            existing: 4
        }
    );
}

#[tokio::test]
async fn fails_when_a_file_is_in_the_way() {
    let dir = temp();
    std::fs::create_dir(dir.path().join("roms")).unwrap();
    std::fs::write(dir.path().join("roms").join("nes"), "not a folder").unwrap();
    assert!(
        generate_folders(GeneratedFolderKind::Roms, dir.path(), &systems())
            .await
            .is_err()
    );
}
