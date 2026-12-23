use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::Game;
use serde_json::{json, Value};

use super::anticheat::{
    anti_cheat_of_paths, find_anti_cheat, game_risk_tags, scan_anti_cheat, AntiCheatScan,
    AntiCheatScanFailure, FsIo, FsIoEntry, ANTICHEAT_SCAN_LIMIT,
};
use crate::util::fs::io_error_from_code;

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-anticheat-")
        .tempdir()
        .unwrap()
}

fn touch(root: &Path, rel: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "").unwrap();
}

fn game_with(metadata: Value) -> Game {
    serde_json::from_value(json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "pc",
        "title": "Game",
        "sortTitle": "game",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://run/1" },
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
    .expect("a valid game")
}

fn dir(name: &str) -> FsIoEntry {
    FsIoEntry {
        name: name.to_string(),
        is_directory: true,
        is_link: false,
    }
}

fn file(name: &str) -> FsIoEntry {
    FsIoEntry {
        name: name.to_string(),
        is_directory: false,
        is_link: false,
    }
}

fn link(name: &str, is_directory: bool) -> FsIoEntry {
    FsIoEntry {
        name: name.to_string(),
        is_directory,
        is_link: true,
    }
}

fn join(parts: &[&str]) -> PathBuf {
    parts.iter().collect()
}

/// A file system made of one function; it notes the folders opened.
struct FakeIo<F> {
    list: F,
    opened: Mutex<Vec<PathBuf>>,
}

fn fake<F>(list: F) -> FakeIo<F>
where
    F: Fn(&Path) -> anyhow::Result<Vec<FsIoEntry>> + Send + Sync,
{
    FakeIo {
        list,
        opened: Mutex::new(Vec::new()),
    }
}

#[async_trait]
impl<F> FsIo for FakeIo<F>
where
    F: Fn(&Path) -> anyhow::Result<Vec<FsIoEntry>> + Send + Sync,
{
    async fn readdir(&self, dir: &Path) -> anyhow::Result<Vec<FsIoEntry>> {
        self.opened.lock().push(dir.to_path_buf());
        (self.list)(dir)
    }
}

// --- gameRiskTags ---

#[test]
fn gathers_risk_tags_from_steam_tags_genres_and_tags_each_once_in_risk_tags_order() {
    let game = game_with(json!({
        "steamTags": { "tags": ["Shooter", "pvp", "Multiplayer"] },
        "genres": ["Massively Multiplayer", "Action"],
        "tags": ["multiplayer", "Free to Play"]
    }));
    assert_eq!(
        game_risk_tags(&game),
        [
            "Free to Play",
            "PvP",
            "Massively Multiplayer",
            "Multiplayer"
        ]
    );
}

#[test]
fn gives_none_for_a_game_without_tags() {
    assert!(game_risk_tags(&game_with(json!({}))).is_empty());
}

// --- antiCheatOfPaths ---

#[test]
fn names_the_anti_cheat_of_a_path() {
    for (path, name) in [
        (
            "easyanticheat/easyanticheat_eos_setup.exe",
            "Easy Anti-Cheat",
        ),
        (
            "EasyAntiCheat/cuisine_royale/EasyAntiCheat_Setup.exe",
            "Easy Anti-Cheat",
        ),
        ("easyanticheat_x64.dll", "Easy Anti-Cheat"),
        ("start_protected_game.exe", "Easy Anti-Cheat"),
        ("Sub/BattlEye/BEService_x64.exe", "BattlEye"),
        ("beclient_x64.dll", "BattlEye"),
        (
            "__Installer/EAAntiCheat/EAAntiCheat.Installer.exe",
            "EA Javelin Anticheat",
        ),
        (
            "EAAntiCheat.GameServiceLauncher.exe",
            "EA Javelin Anticheat",
        ),
        (
            "live/ShooterGame/Binaries/Win64/VALORANT-Win64-Shipping.exe",
            "Riot Vanguard",
        ),
        ("Game/League of Legends.exe", "Riot Vanguard"),
        ("pso2_bin/GameGuard.des", "nProtect GameGuard"),
        ("XIGNCODE/x3.xem", "XIGNCODE3"),
        ("pb/pbsv.dll", "PunkBuster"),
        ("pb/pbcl.dll", "PunkBuster"),
        ("install/punkbuster/", "PunkBuster"),
        ("Binaries/pbsvc.exe", "PunkBuster"),
        ("AceAntibotClient/InGame/x64/ACE-ATS64.dll", "ACE"),
        ("game/deltaforce/binaries/win64/anticheatexpert/", "ACE"),
        ("Randgrid.sys", "Ricochet"),
        ("mhypbase.dll", "HoYoKProtect"),
        ("equ8_conf.json", "EQU8"),
    ] {
        assert_eq!(anti_cheat_of_paths(&[path]), [name], "{path}");
    }
}

#[test]
fn ignores_near_misses() {
    assert!(anti_cheat_of_paths(&[
        "pb/",
        "pb/readme.txt",
        "my_easyanticheat_notes.txt",
        "battleyeless.exe",
        "notstart_protected_game.exe",
        "sub/start_protected_game.exe",
        "game.exe",
        "xem/",
        "gameguard.desc",
        "beservice.exe.bak",
    ])
    .is_empty());
}

#[test]
fn lists_each_anti_cheat_once_in_a_fixed_order() {
    assert_eq!(
        anti_cheat_of_paths(&[
            "battleye/beservice.exe",
            "easyanticheat/",
            "easyanticheat_x64.dll"
        ]),
        ["Easy Anti-Cheat", "BattlEye"]
    );
}

// --- findAntiCheat ---

#[tokio::test]
async fn finds_anti_cheat_files_and_folders_in_the_game_folder() {
    let tmp = temp();
    let root = tmp.path();
    touch(root, "EasyAntiCheat/EasyAntiCheat_EOS_Setup.exe");
    touch(root, "BattlEye/BEService_x64.exe");
    touch(root, "Game.exe");
    assert_eq!(
        find_anti_cheat(root, None).await.unwrap(),
        ["Easy Anti-Cheat", "BattlEye"]
    );
}

#[tokio::test]
async fn finds_a_folder_five_names_deep_but_not_deeper() {
    let tmp = temp();
    let root = tmp.path();
    touch(
        root,
        "Game/DeltaForce/Binaries/Win64/AntiCheatExpert/InGame/x64/ACE-ATS64.dll",
    );
    assert_eq!(find_anti_cheat(root, None).await.unwrap(), ["ACE"]);
    std::fs::remove_dir_all(root.join("Game")).unwrap();
    touch(root, "a/b/c/d/e/Randgrid.sys");
    assert!(find_anti_cheat(root, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn gives_nothing_for_a_clean_or_missing_folder() {
    let tmp = temp();
    let root = tmp.path();
    touch(root, "bin/game.exe");
    assert!(find_anti_cheat(root, None).await.unwrap().is_empty());
    assert!(find_anti_cheat(&root.join("missing"), None)
        .await
        .unwrap()
        .is_empty());
}

/// `symlink(target, path, 'junction')`: a junction needs no privilege on Windows; elsewhere the type is ignored.
fn junction(target: &Path, path: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(path)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, path).unwrap();
}

#[tokio::test]
async fn does_not_follow_junctions() {
    let tmp = temp();
    let root = tmp.path();
    let outside = tempfile::Builder::new()
        .prefix("playout-anticheat-out-")
        .tempdir()
        .unwrap();
    touch(outside.path(), "BattlEye/BEService.exe");
    junction(outside.path(), &root.join("linked"));
    // The link is there and leads to the files: only the scan passes over it.
    assert!(root
        .join("linked")
        .join("BattlEye")
        .join("BEService.exe")
        .is_file());
    assert!(find_anti_cheat(root, None).await.unwrap().is_empty());
}

#[tokio::test]
async fn skips_links_windows_apps_and_unreadable_subfolders_and_says_the_scan_was_incomplete() {
    let io = fake(|path: &Path| {
        if path == Path::new("G") {
            let mut entries = vec![
                link("Link", true),
                dir("WindowsApps"),
                dir("Broken"),
                link("Randgrid.sys", false),
            ];
            entries.extend((0..30000).map(|i| file(&format!("f{i}.pak"))));
            entries.push(file("BEService.exe"));
            return Ok(entries);
        }
        if path == join(&["G", "Broken"]) {
            anyhow::bail!("EPERM");
        }
        Ok(vec![file("Randgrid.sys")])
    });
    assert_eq!(
        scan_anti_cheat(Path::new("G"), Some(&io)).await.unwrap(),
        AntiCheatScan {
            names: vec!["BattlEye".into()],
            complete: false
        }
    );
    assert_eq!(
        *io.opened.lock(),
        [PathBuf::from("G"), join(&["G", "Broken"])]
    );
    assert_eq!(
        find_anti_cheat(Path::new("G"), Some(&io)).await.unwrap(),
        ["BattlEye"]
    );
}

#[tokio::test]
async fn throws_for_a_protected_windows_apps_or_unreadable_game_folder_instead_of_giving_none() {
    let empty = fake(|_: &Path| Ok(Vec::new()));
    let denied = fake(|_: &Path| Err(io_error_from_code("EPERM").into()));
    for path in [
        "C:\\Program Files\\WindowsApps\\Game_1.0_x64__abc",
        "D:/XboxGames/windowsapps/Game",
    ] {
        let err = find_anti_cheat(Path::new(path), Some(&empty))
            .await
            .unwrap_err();
        assert_eq!(err.reason, AntiCheatScanFailure::Protected);
    }
    let err = find_anti_cheat(Path::new("G"), Some(&denied))
        .await
        .unwrap_err();
    assert_eq!(err.reason, AntiCheatScanFailure::Unreadable);
    // Not a WindowsApps segment: scanned as usual.
    assert!(
        find_anti_cheat(Path::new("C:\\Games\\MyWindowsAppsGame"), Some(&empty))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn reaches_deep_anti_cheat_folders_past_a_folder_of_many_loose_files() {
    let tree: HashMap<PathBuf, Vec<FsIoEntry>> = HashMap::from([
        (join(&["G"]), vec![dir("Game")]),
        (
            join(&["G", "Game"]),
            vec![dir("Content"), dir("DeltaForce")],
        ),
        (
            join(&["G", "Game", "Content"]),
            (0..20001)
                .map(|i| file(&format!("asset{i}.uasset")))
                .collect(),
        ),
        (join(&["G", "Game", "DeltaForce"]), vec![dir("Binaries")]),
        (
            join(&["G", "Game", "DeltaForce", "Binaries"]),
            vec![dir("Win64")],
        ),
        (
            join(&["G", "Game", "DeltaForce", "Binaries", "Win64"]),
            vec![dir("AntiCheatExpert")],
        ),
    ]);
    let io = fake(move |path: &Path| Ok(tree.get(path).cloned().unwrap_or_default()));
    assert_eq!(
        scan_anti_cheat(Path::new("G"), Some(&io)).await.unwrap(),
        AntiCheatScan {
            names: vec!["ACE".into()],
            complete: true
        }
    );
}

fn segments(path: &Path) -> usize {
    path.components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count()
}

#[tokio::test]
async fn stops_at_the_folder_limit_and_treats_a_cut_short_scan_that_found_nothing_as_unknown() {
    // 30 subfolders in every folder down to the third level, which is empty: 1 + 30 + 900 + 27000 folders within
    // reach, so the limit is met on the third level. Every name read is tested against every rule, so the tree is
    // kept to about 28,000 names.
    let subfolders: Vec<FsIoEntry> = (0..30).map(|i| dir(&format!("d{i}"))).collect();
    let io = fake(move |path: &Path| {
        Ok(if segments(path) < 4 {
            subfolders.clone()
        } else {
            Vec::new()
        })
    });
    assert_eq!(
        scan_anti_cheat(Path::new("G"), Some(&io)).await.unwrap(),
        AntiCheatScan {
            names: Vec::new(),
            complete: false
        }
    );
    {
        let mut opened = io.opened.lock();
        assert_eq!(opened.len(), ANTICHEAT_SCAN_LIMIT);
        // Nearest the top first, each folder once: the last one opened is on the third level down.
        assert_eq!(
            opened.iter().collect::<HashSet<_>>().len(),
            ANTICHEAT_SCAN_LIMIT
        );
        assert_eq!(opened[1 + 30 + 900], join(&["G", "d0", "d0", "d0"]));
        assert_eq!(segments(opened.last().unwrap()), 4);
        opened.clear();
    }
    let err = find_anti_cheat(Path::new("G"), Some(&io))
        .await
        .unwrap_err();
    assert_eq!(err.reason, AntiCheatScanFailure::Incomplete);
    assert_eq!(io.opened.lock().len(), ANTICHEAT_SCAN_LIMIT);
}

#[tokio::test]
async fn opens_subfolders_breadth_first_and_passes_over_unreadable_ones() {
    let io = fake(|path: &Path| {
        if path == Path::new("G") {
            return Ok(vec![dir("Broken"), dir("BattlEye")]);
        }
        if path == join(&["G", "Broken"]) {
            anyhow::bail!("EPERM");
        }
        Ok(vec![file("BEClient_x64.dll")])
    });
    assert_eq!(
        find_anti_cheat(Path::new("G"), Some(&io)).await.unwrap(),
        ["BattlEye"]
    );
}
