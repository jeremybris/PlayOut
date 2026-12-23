//! Port of `src/main/recomp/import.test.ts`.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use playout_shared::recomp::{
    RecompCatalogFetchedAt, RecompEntry, RecompHost, RecompImportLauncher, RecompImportMatch,
};
use serde_json::json;
use tempfile::TempDir;

use super::catalog::RecompCatalog;
use super::import::{
    detect_import, match_candidate, only_launcher_leftovers, rebase_into, rewrite_old_paths,
    version_from_text, ImportCandidate, ImportMatch, ImportRefused, ImportRepo,
};
use super::service::stub_entry;

fn tmp_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("recomp-import-")
        .tempdir()
        .expect("a temp folder")
}

async fn file(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.expect("mkdir");
    }
    tokio::fs::write(path, text).await.expect("write");
}

async fn mkdir(path: impl AsRef<Path>) {
    tokio::fs::create_dir_all(path.as_ref())
        .await
        .expect("mkdir");
}

async fn read(path: impl AsRef<Path>) -> String {
    tokio::fs::read_to_string(path.as_ref())
        .await
        .expect("read")
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn picked<P: AsRef<Path>>(paths: &[P]) -> Vec<String> {
    paths.iter().map(s).collect()
}

/// A Quiver Launcher folder as the user's: apps.json, QuiverLauncher.exe, apps\<GameName>-<Project>.
async fn quiver(root: &Path) -> PathBuf {
    file(root.join("QuiverLauncher.exe"), "x").await;
    file(root.join(".portable"), "").await;
    file(
        root.join("settings.json"),
        &json!({ "AppsPath": "" }).to_string(),
    )
    .await;
    file(
        root.join("apps.json"),
        &json!({
            "apps": [
                {
                    "name": "Skate",
                    "folderName": "Skate-Skate1Recompiled",
                    "repository": "someone/Skate1Recompiled",
                    "project": "Skate1Recompiled"
                },
                {
                    "name": "Burnout Revenge",
                    "folderName": "BurnoutRevenge-Xerenge",
                    "repository": "Shipa-2/Xerenge"
                },
                {
                    "name": "Some GitLab Port",
                    "folderName": "SomePort-Port",
                    "repository": "group/port",
                    "repositorySource": "gitlab"
                },
                { "name": "FreeRCT", "folderName": "RollerCoasterTycoon-FreeRCT", "repository": null }
            ]
        })
        .to_string(),
    )
    .await;
    let apps = root.join("Apps");
    let skate = apps.join("Skate-Skate1Recompiled");
    file(skate.join("skate1.exe"), "x").await;
    file(skate.join("version.txt"), "v0.2.0\n").await;
    file(
        skate.join("installed-build.txt"),
        &format!("Skate1-PC-v0.2.0.zip\n{}\n", "a".repeat(64)),
    )
    .await;
    file(
        skate.join("selected_executable.txt"),
        &s(root
            .join("Apps")
            .join("Skate-Skate1Recompiled")
            .join("skate1.exe")),
    )
    .await;
    let burnout = apps.join("BurnoutRevenge-Xerenge");
    file(burnout.join("Xerenge-Setup.exe"), "x").await;
    file(burnout.join("version.txt"), "V3").await;
    file(apps.join("SomePort-Port").join("port.exe"), "x").await;
    file(
        apps.join("RollerCoasterTycoon-FreeRCT")
            .join("Place app files here.txt"),
        "x",
    )
    .await;
    mkdir(apps.join(".staging")).await;
    apps
}

// --- detectImport: Quiver Launcher ----------------------------------------------------------------------------------

#[tokio::test]
async fn reads_the_launchers_folder_apps_json_names_each_apps_repository_placeholders_are_not_installs(
) {
    let tmp = tmp_dir();
    let root = tmp.path().join("Quiver Launcher");
    quiver(&root).await;
    let detection = detect_import(&picked(&[&root]), None).await;
    let candidates = detection.candidates;
    let mut names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["Burnout Revenge", "Skate", "Some GitLab Port"]);
    assert_eq!(detection.ignored, 1);
    let skate = candidates
        .iter()
        .find(|c| c.name == "Skate")
        .expect("Skate");
    assert_eq!(skate.launcher, RecompImportLauncher::Quiver);
    assert_eq!(
        skate.repo,
        Some(ImportRepo {
            host: RecompHost::Github,
            repo: "someone/Skate1Recompiled".to_string()
        })
    );
    assert_eq!(skate.tag.as_deref(), Some("v0.2.0"));
    assert_eq!(skate.asset.as_deref(), Some("Skate1-PC-v0.2.0.zip"));
    assert_eq!(skate.sha256, Some("a".repeat(64)));
    assert!(skate.release_files.is_empty());
    assert!(!skate.installer_only);
    assert!(skate
        .user_exe
        .as_deref()
        .is_some_and(|exe| exe.ends_with("skate1.exe")));
    assert_eq!(
        candidates
            .iter()
            .find(|c| c.name == "Some GitLab Port")
            .expect("the GitLab port")
            .repo,
        Some(ImportRepo {
            host: RecompHost::Gitlab,
            repo: "group/port".to_string()
        })
    );
    assert!(
        candidates
            .iter()
            .find(|c| c.name == "Burnout Revenge")
            .expect("Burnout Revenge")
            .installer_only
    );
}

#[tokio::test]
async fn reads_the_apps_folder_and_one_app_folder_the_same_way() {
    let tmp = tmp_dir();
    let root = tmp.path().join("Quiver Launcher");
    let apps = quiver(&root).await;
    assert_eq!(
        detect_import(&picked(&[&apps]), None)
            .await
            .candidates
            .len(),
        3
    );
    let one = detect_import(&picked(&[&apps.join("Skate-Skate1Recompiled")]), None).await;
    let names: Vec<&str> = one.candidates.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["Skate"]);
}

#[tokio::test]
async fn finds_a_quiver_launcher_folder_among_the_picked_folders_children_one_level_only() {
    let tmp = tmp_dir();
    quiver(&tmp.path().join("Desktop").join("Quiver Launcher")).await;
    assert_eq!(
        detect_import(&picked(&[&tmp.path().join("Desktop")]), None)
            .await
            .candidates
            .len(),
        3
    );
    // Two levels down is not looked at.
    assert_eq!(
        detect_import(&picked(&[tmp.path()]), None)
            .await
            .candidates
            .len(),
        0
    );
}

// --- detectImport: RecompLauncher -----------------------------------------------------------------------------------

#[tokio::test]
async fn reads_a_library_each_folder_is_the_app_id_recomplauncher_json_names_the_repository_a_version_file_is_read(
) {
    let tmp = tmp_dir();
    let lib = tmp.path().join("Recomp Library");
    mkdir(lib.join(".staging")).await;
    mkdir(lib.join(".backups").join("downhill-revived").join("saves")).await;
    file(lib.join("zelda64recomp").join("Zelda64Recompiled.exe"), "x").await;
    file(lib.join("xcx-recomp").join("xcx.exe"), "x").await;
    file(
        lib.join("xcx-recomp").join("VERSION.txt"),
        "ProjectVersion=0.1.21\n",
    )
    .await;
    file(lib.join("ssx-recomp").join("ssx-recomp.exe"), "x").await;
    file(
        lib.join("ssx-recomp").join("recomplauncher.json"),
        &json!({
            "format": 1,
            "name": "SSX",
            "repo": "AmarilloNL/ssx-recomp",
            "game": { "kind": "iso_or_folder" }
        })
        .to_string(),
    )
    .await;
    file(lib.join("downhill-revived").join("downhill.exe"), "x").await;
    file(lib.join("burnout3").join("Burnout3-Setup.exe"), "x").await;
    mkdir(lib.join("empty")).await;
    let detection = detect_import(&picked(&[&lib]), None).await;
    let candidates = detection.candidates;
    let ids: Vec<Option<&str>> = candidates.iter().map(|c| c.rl_id.as_deref()).collect();
    assert_eq!(
        ids,
        [
            Some("burnout3"),
            Some("downhill-revived"),
            Some("ssx-recomp"),
            Some("xcx-recomp"),
            Some("zelda64recomp")
        ]
    );
    assert_eq!(detection.ignored, 1);
    let by_id = |id: &str| -> &ImportCandidate {
        candidates
            .iter()
            .find(|c| c.rl_id.as_deref() == Some(id))
            .expect("the app")
    };
    let ssx = by_id("ssx-recomp");
    assert_eq!(ssx.launcher, RecompImportLauncher::Recomplauncher);
    assert_eq!(ssx.name, "SSX");
    assert_eq!(
        ssx.repo,
        Some(ImportRepo {
            host: RecompHost::Github,
            repo: "AmarilloNL/ssx-recomp".to_string()
        })
    );
    assert!(ssx.reads_game_in_place);
    assert_eq!(by_id("xcx-recomp").tag.as_deref(), Some("0.1.21"));
    assert_eq!(by_id("zelda64recomp").tag, None);
    assert!(by_id("burnout3").installer_only);
    assert_eq!(
        by_id("downhill-revived").launcher_backups,
        Some(s(lib.join(".backups").join("downhill-revived")))
    );
}

// Rust only: the app folders come in the order of `localeCompare` (an accent counts after the letters), not in that of
// the code points.
#[tokio::test]
async fn lists_the_app_folders_in_locale_order() {
    let tmp = tmp_dir();
    let lib = tmp.path().join("Recomp Library");
    mkdir(lib.join(".backups")).await;
    for id in ["pokz", "pok\u{e9}mon", "poka"] {
        file(lib.join(id).join("game.exe"), "x").await;
    }
    let detection = detect_import(&picked(&[&lib]), None).await;
    let ids: Vec<Option<&str>> = detection
        .candidates
        .iter()
        .map(|c| c.rl_id.as_deref())
        .collect();
    assert_eq!(ids, [Some("poka"), Some("pok\u{e9}mon"), Some("pokz")]);
}

#[tokio::test]
async fn reads_one_app_folder_of_a_library() {
    let tmp = tmp_dir();
    let lib = tmp.path().join("Recomp Library");
    mkdir(lib.join(".downloads")).await;
    file(lib.join("zelda64recomp").join("Zelda64Recompiled.exe"), "x").await;
    let detection = detect_import(&picked(&[&lib.join("zelda64recomp")]), None).await;
    let found: Vec<(RecompImportLauncher, Option<&str>)> = detection
        .candidates
        .iter()
        .map(|c| (c.launcher, c.rl_id.as_deref()))
        .collect();
    assert_eq!(
        found,
        [(RecompImportLauncher::Recomplauncher, Some("zelda64recomp"))]
    );
}

// --- detectImport: Decomp Buddy -------------------------------------------------------------------------------------

fn manifest(over: serde_json::Value) -> String {
    let mut data = json!({
        "decompBuddyVersion": 1,
        "setUpAt": "2026-10-01T10:00:00.000Z",
        "target": "windows",
        "repo": "Zelda64Recomp/Zelda64Recomp",
        "repoUrl": "https://github.com/Zelda64Recomp/Zelda64Recomp",
        "release": {
            "tag": "v1.2.2",
            "url": "https://github.com/x/releases/v1.2.2",
            "files": ["Zelda64Recompiled.exe", "assets\\a.bin"]
        },
        "folder": "Zelda 64 - N64",
        "status": "ready",
        "plan": {
            "game_title": "The Legend of Zelda: Majora's Mask",
            "console": "N64",
            "build": { "executable": "Zelda64Recompiled.exe" }
        }
    });
    if let (Some(data), Some(over)) = (data.as_object_mut(), over.as_object()) {
        for (key, value) in over {
            data.insert(key.clone(), value.clone());
        }
    }
    data.to_string()
}

#[tokio::test]
async fn reads_decomp_buddy_json_in_each_game_folder_a_set_up_for_a_console_is_refused() {
    let tmp = tmp_dir();
    let games = tmp.path().join("Games").join("Decomp Buddy");
    file(
        games.join("Zelda 64 - N64").join("decomp-buddy.json"),
        &manifest(json!({})),
    )
    .await;
    file(
        games.join("Zelda 64 - N64").join("Zelda64Recompiled.exe"),
        "x",
    )
    .await;
    file(
        games.join("Phone - Android").join("decomp-buddy.json"),
        &manifest(json!({ "target": "android" })),
    )
    .await;
    file(games.join("Phone - Android").join("game.apk"), "x").await;
    mkdir(games.join("Console Games")).await;
    let detection = detect_import(&picked(&[&games]), None).await;
    assert_eq!(detection.ignored, 1);
    let zelda = detection
        .candidates
        .iter()
        .find(|c| c.refused.is_none())
        .expect("the Windows set-up");
    assert_eq!(zelda.launcher, RecompImportLauncher::Decompbuddy);
    assert_eq!(zelda.name, "The Legend of Zelda: Majora's Mask");
    assert_eq!(
        zelda.repo,
        Some(ImportRepo {
            host: RecompHost::Github,
            repo: "Zelda64Recomp/Zelda64Recomp".to_string()
        })
    );
    assert_eq!(zelda.tag.as_deref(), Some("v1.2.2"));
    assert_eq!(zelda.exe_hint.as_deref(), Some("Zelda64Recompiled.exe"));
    assert_eq!(
        zelda.release_files,
        ["zelda64recompiled.exe", "assets/a.bin"]
    );
    assert_eq!(
        zelda.installed_at.as_deref(),
        Some("2026-10-01T10:00:00.000Z")
    );
    assert!(detection
        .candidates
        .iter()
        .any(|c| c.refused == Some(ImportRefused::NotWindows)));
}

#[tokio::test]
async fn skips_folders_it_is_told_to_the_recompilations_folder() {
    let tmp = tmp_dir();
    let games = tmp.path().join("Games");
    file(
        games.join("A").join("decomp-buddy.json"),
        &manifest(json!({})),
    )
    .await;
    file(
        games.join("B").join("decomp-buddy.json"),
        &manifest(json!({})),
    )
    .await;
    let skip = |dir: &Path| dir.to_string_lossy().ends_with('B');
    let detection = detect_import(&picked(&[&games]), Some(&skip)).await;
    assert_eq!(detection.candidates.len(), 1);
}

// --- matchCandidate -------------------------------------------------------------------------------------------------

fn entry(id: &str, repo: &str, game: &str) -> RecompEntry {
    RecompEntry {
        repo: repo.to_string(),
        game: game.to_string(),
        ..stub_entry(id, None)
    }
}

fn catalog_of(list: &[RecompEntry], rl: &[(&str, Vec<&str>)]) -> RecompCatalog {
    let mut by_repo: IndexMap<String, Vec<String>> = IndexMap::new();
    for e in list {
        let key = format!("{}:{}", e.host.as_str(), e.repo).to_lowercase();
        by_repo.entry(key).or_default().push(e.id.clone());
    }
    RecompCatalog {
        entries: list.iter().map(|e| (e.id.clone(), e.clone())).collect(),
        titles: IndexMap::new(),
        by_repo,
        by_rl: Some(
            rl.iter()
                .map(|(id, ids)| (id.to_string(), ids.iter().map(|i| i.to_string()).collect()))
                .collect(),
        ),
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        },
        offline: Vec::new(),
    }
}

fn candidate() -> ImportCandidate {
    ImportCandidate {
        folder: "C:\\x".to_string(),
        launcher: RecompImportLauncher::Quiver,
        name: "X".to_string(),
        other_names: Vec::new(),
        repo: None,
        rl_id: None,
        tag: None,
        asset: None,
        sha256: None,
        exe_hint: None,
        user_exe: None,
        release_files: Vec::new(),
        installed_at: None,
        installer_only: false,
        reads_game_in_place: false,
        launcher_backups: None,
        refused: None,
    }
}

fn github(repo: &str) -> Option<ImportRepo> {
    Some(ImportRepo {
        host: RecompHost::Github,
        repo: repo.to_string(),
    })
}

struct MatchFixture {
    ssx3a: RecompEntry,
    ssx3b: RecompEntry,
    sonic1: RecompEntry,
    sonic2: RecompEntry,
    moved: RecompEntry,
    cat: RecompCatalog,
}

fn match_fixture() -> MatchFixture {
    let ssx3a = entry(
        "github:bertibertig/ssx3-recomp",
        "bertibertig/SSX3-Recomp",
        "SSX 3",
    );
    let ssx3b = entry(
        "github:koenhendriks/ssx3-recomp",
        "koenhendriks/SSX3-recomp",
        "SSX 3",
    );
    let sonic1 = entry("github:rdc/decomp#sonic-1", "rdc/decomp", "Sonic 1");
    let sonic2 = entry("github:rdc/decomp#sonic-2", "rdc/decomp", "Sonic 2");
    let moved = entry(
        "github:harbourmasters/2ship2harkinian",
        "HarbourMasters/2ship2harkinian",
        "Majora's Mask",
    );
    let cat = catalog_of(
        &[
            ssx3a.clone(),
            ssx3b.clone(),
            sonic1.clone(),
            sonic2.clone(),
            moved.clone(),
        ],
        &[("ssx3-recomp", vec![ssx3b.id.as_str()])],
    );
    MatchFixture {
        ssx3a,
        ssx3b,
        sonic1,
        sonic2,
        moved,
        cat,
    }
}

#[test]
fn goes_by_repository_first_the_same_game_from_two_projects_is_never_mixed_up() {
    let f = match_fixture();
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                repo: github("BertiBertig/SSX3-Recomp"),
                ..candidate()
            },
            Some(&f.cat)
        ),
        ImportMatch {
            match_: RecompImportMatch::Repo,
            ids: vec![f.ssx3a.id.clone()]
        }
    );
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                rl_id: Some("ssx3-recomp".to_string()),
                name: "SSX 3".to_string(),
                ..candidate()
            },
            Some(&f.cat)
        ),
        ImportMatch {
            match_: RecompImportMatch::LauncherId,
            ids: vec![f.ssx3b.id.clone()]
        }
    );
}

#[test]
fn a_multi_game_repository_gives_every_game_to_choose_from() {
    let f = match_fixture();
    let m = match_candidate(
        &ImportCandidate {
            repo: github("rdc/decomp"),
            ..candidate()
        },
        Some(&f.cat),
    );
    assert_eq!(m.match_, RecompImportMatch::Repo);
    let mut ids = m.ids.clone();
    ids.sort();
    let mut expected = vec![f.sonic1.id.clone(), f.sonic2.id.clone()];
    expected.sort();
    assert_eq!(ids, expected);
}

#[test]
fn a_project_that_moved_owner_or_the_game_name_alone_is_only_a_suggestion() {
    let f = match_fixture();
    let title = ImportMatch {
        match_: RecompImportMatch::Title,
        ids: vec![f.moved.id.clone()],
    };
    let none = ImportMatch {
        match_: RecompImportMatch::None,
        ids: Vec::new(),
    };
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                repo: github("2ship2harkinian/2ship2harkinian"),
                ..candidate()
            },
            Some(&f.cat)
        ),
        title
    );
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                name: "Majora's Mask".to_string(),
                ..candidate()
            },
            Some(&f.cat)
        ),
        title
    );
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                name: "Metroid Prime 2".to_string(),
                rl_id: Some("metroidprime2port".to_string()),
                ..candidate()
            },
            Some(&f.cat)
        ),
        none
    );
    assert_eq!(
        match_candidate(
            &ImportCandidate {
                name: "X".to_string(),
                ..candidate()
            },
            None
        ),
        none
    );
}

// --- versionFromText ------------------------------------------------------------------------------------------------

#[test]
fn reads_the_versions_projects_write() {
    assert_eq!(
        version_from_text("ProjectVersion=0.0.8").as_deref(),
        Some("0.0.8")
    );
    assert_eq!(
        version_from_text("0.4.1+6151ac4f").as_deref(),
        Some("0.4.1")
    );
    assert_eq!(
        version_from_text("ico-pc v0.11.8 built 2026-10-01").as_deref(),
        Some("0.11.8")
    );
    assert_eq!(
        version_from_text("{\"version\":\"v0.1.13\"}").as_deref(),
        Some("0.1.13")
    );
    assert_eq!(version_from_text("nothing here"), None);
}

// --- rewriteOldPaths ------------------------------------------------------------------------------------------------

// The paths of these tests are spelled with "\", as the TypeScript tests spelled them: they are Windows' own.
#[cfg(windows)]
#[tokio::test]
async fn rewrites_the_old_folder_in_small_settings_files_kept_as_playout_old_not_in_logs() {
    let tmp = tmp_dir();
    let from = tmp
        .path()
        .join("Quiver Launcher")
        .join("apps")
        .join("FableII-FableIIRecompiled");
    let to = tmp.path().join("Recompilations").join("Fable II (x-fable)");
    let (from_s, to_s) = (s(&from), s(&to));
    let from_upper = from_s.replacen("\\apps\\", "\\Apps\\", 1);
    file(
        to.join("launcher-game-path.txt"),
        &format!("{from_upper}\\game\\default.xex"),
    )
    .await;
    file(
        to.join("user").join("launcher_settings.json"),
        &json!({ "sys_modules": format!("{from_s}\\sys"), "other": format!("{from_s}2\\keep") })
            .to_string(),
    )
    .await;
    file(to.join("quiver-launch.log"), &format!("{from_s}\\x")).await;
    let changed = rewrite_old_paths(&to, &from, &to).await.expect("rewrite");
    assert_eq!(changed.len(), 2);
    assert_eq!(
        read(to.join("launcher-game-path.txt")).await,
        format!("{to_s}\\game\\default.xex")
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&read(to.join("user").join("launcher_settings.json")).await)
            .expect("json");
    assert_eq!(parsed["sys_modules"], json!(format!("{to_s}\\sys")));
    // A different folder whose name only starts the same is left alone.
    assert_eq!(parsed["other"], json!(format!("{from_s}2\\keep")));
    assert_eq!(
        read(to.join("quiver-launch.log")).await,
        format!("{from_s}\\x")
    );
    assert!(read(to.join("launcher-game-path.txt.playout-old"))
        .await
        .contains("default.xex"));
}

#[cfg(windows)]
#[test]
fn rebases_a_path_inside_the_old_folder() {
    assert_eq!(
        rebase_into("C:\\A\\Apps\\X\\x.exe", "C:\\A\\apps\\X", "D:\\R\\X (x)"),
        Some(PathBuf::from("D:\\R\\X (x)\\x.exe"))
    );
    assert_eq!(
        rebase_into("C:\\Games\\Burnout\\b.exe", "C:\\A\\apps\\X", "D:\\R"),
        None
    );
}

// --- import review fixes --------------------------------------------------------------------------------------------

#[tokio::test]
async fn rewrite_old_paths_never_rewrites_another_folder_that_only_starts_with_the_old_name() {
    let tmp = tmp_dir();
    let from = tmp.path().join("Lib").join("Zelda");
    let to = tmp.path().join("New").join("Zelda (z)");
    let cfg = to.join("settings.ini");
    let sibling = s(tmp.path().join("Lib").join("Zelda 2").join("save.dat"));
    file(
        &cfg,
        &format!(
            "other={sibling}\nmine={}\nend={}\n",
            s(from.join("game.exe")),
            s(&from)
        ),
    )
    .await;
    rewrite_old_paths(&to, &from, &to).await.expect("rewrite");
    assert_eq!(
        read(&cfg).await,
        format!(
            "other={sibling}\nmine={}\nend={}\n",
            s(to.join("game.exe")),
            s(&to)
        )
    );
}

#[tokio::test]
async fn rewrite_old_paths_keeps_every_other_byte_of_a_file_that_is_not_utf_8_an_ansi_ini() {
    let tmp = tmp_dir();
    let from = tmp.path().join("Lib").join("Zelda");
    let to = tmp.path().join("New").join("Zelda (z)");
    let cfg = to.join("config.ini");
    let mut head: Vec<u8> = b"name=Pok".to_vec();
    head.push(0xe9);
    head.extend_from_slice(b"mon\n");
    mkdir(&to).await;
    // The temp folder's path is ASCII here, so its latin1 bytes are its UTF-8 bytes.
    let line = |dir: &Path| format!("path={}\n", s(dir.join("game.exe"))).into_bytes();
    let mut before = head.clone();
    before.extend(line(&from));
    tokio::fs::write(&cfg, &before).await.expect("write");
    rewrite_old_paths(&to, &from, &to).await.expect("rewrite");
    let mut after = head.clone();
    after.extend(line(&to));
    assert_eq!(tokio::fs::read(&cfg).await.expect("read"), after);
}

#[tokio::test]
async fn rewrite_old_paths_always_keeps_the_file_first_beside_an_earlier_backup() {
    let tmp = tmp_dir();
    let from = tmp.path().join("Lib").join("Zelda");
    let to = tmp.path().join("New").join("Zelda (z)");
    let cfg = to.join("a.json");
    let before = json!({ "p": s(from.join("x")) }).to_string();
    file(&cfg, &before).await;
    let old = PathBuf::from(format!("{}.playout-old", s(&cfg)));
    let old2 = PathBuf::from(format!("{}.playout-old-2", s(&cfg)));
    file(&old, "unrelated older file").await;
    rewrite_old_paths(&to, &from, &to).await.expect("rewrite");
    assert_eq!(read(&old).await, "unrelated older file");
    assert_eq!(read(&old2).await, before);
    assert!(!read(&cfg).await.contains("Lib"));
}

#[tokio::test]
async fn quivers_apps_folder_without_its_quiver_folder_beside_it_is_still_read_as_quivers_not_recomp_launchers(
) {
    let tmp = tmp_dir();
    let apps = tmp.path().join("Custom").join("apps");
    mkdir(apps.join(".staging")).await;
    mkdir(apps.join(".downloads")).await;
    let ssx = apps.join("SSX3-SSX3Recomp");
    file(ssx.join("version.txt"), "v1.0").await;
    file(
        ssx.join("installed-build.txt"),
        &format!("ssx3.zip\n{}", "a".repeat(64)),
    )
    .await;
    file(ssx.join("ssx3.exe"), "MZ").await;
    for chosen in [&apps, &ssx] {
        let detection = detect_import(&picked(&[chosen]), None).await;
        assert_eq!(detection.candidates.len(), 1);
        let found = &detection.candidates[0];
        assert_eq!(found.launcher, RecompImportLauncher::Quiver);
        assert_eq!(found.tag.as_deref(), Some("v1.0"));
        assert_eq!(found.rl_id, None);
        assert_eq!(found.sha256, Some("a".repeat(64)));
    }
}

#[tokio::test]
async fn a_quiver_apps_folder_set_to_documents_offers_only_quivers_own_apps() {
    let tmp = tmp_dir();
    let docs = tmp.path().join("Documents");
    file(
        docs.join("Emulation").join("saves").join("memcard.ps2"),
        "card",
    )
    .await;
    file(docs.join("My Games").join("x.sav"), "x").await;
    file(docs.join("Listed").join("game.exe"), "MZ").await;
    let q = tmp.path().join("Quiver Launcher");
    file(q.join("QuiverLauncher.exe"), "x").await;
    file(
        q.join("apps.json"),
        &json!({ "apps": [{ "folderName": "Listed", "repository": "a/b", "name": "Listed" }] })
            .to_string(),
    )
    .await;
    file(
        q.join("settings.json"),
        &json!({ "AppsPath": s(&docs) }).to_string(),
    )
    .await;
    let detection = detect_import(&picked(&[&q]), None).await;
    let folders: Vec<&str> = detection
        .candidates
        .iter()
        .map(|c| c.folder.as_str())
        .collect();
    assert_eq!(folders, [s(docs.join("Listed"))]);
}

#[tokio::test]
async fn only_launcher_leftovers_quivers_placeholder_is_a_leftover_anything_else_is_not() {
    let tmp = tmp_dir();
    let a = tmp.path().join("a");
    file(a.join("Place app files here.txt"), "").await;
    assert!(only_launcher_leftovers(&a).await);
    file(a.join("save.dat"), "x").await;
    assert!(!only_launcher_leftovers(&a).await);
    let b = tmp.path().join("b");
    mkdir(b.join("sub")).await;
    assert!(!only_launcher_leftovers(&b).await);
}
