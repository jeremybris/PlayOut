// PORT-NOTE: the tests that spell Windows paths out ("C:\\Users\\Ann", "%LOCALAPPDATA%\\...") only run on Windows, as
// the TypeScript suite did; the others use the platform's own paths.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::json;
use tempfile::TempDir;

use playout_shared::recomp::{InstalledRecomp, RecompEntry, RecompSaveSource};

use super::saves::{
    detect_save_folders, expand_save_paths, expand_save_template, find_save_folders, hash_saves,
    is_plausible_save_folder, is_safe_save_root, list_save_files, looks_like_save, name_tokens,
    read_developer_saves, resolve_save_paths, snapshot_save_candidates, to_save_template,
    FindSaveFoldersOptions, ResolvedSavePaths, SaveContext, FIND_MAX_FILES, LISTED_AS_LINKS,
};
use crate::util::paths::KnownFolders;

const PROFILE: &str = "C:\\Users\\Ann";

fn static_folders() -> KnownFolders {
    KnownFolders {
        user_profile: PathBuf::from(PROFILE),
        app_data: PathBuf::from("C:\\Users\\Ann\\AppData\\Roaming"),
        local_app_data: PathBuf::from("C:\\Users\\Ann\\AppData\\Local"),
        program_data: PathBuf::from("C:\\ProgramData"),
        program_files: PathBuf::from("C:\\Program Files"),
        program_files_x86: PathBuf::from("C:\\Program Files (x86)"),
        public_dir: PathBuf::from("C:\\Users\\Public"),
        system_drive: "C:".to_string(),
    }
}

fn static_ctx() -> SaveContext {
    SaveContext {
        install: PathBuf::from("D:\\Games\\Recompilations\\Zelda64"),
        folders: static_folders(),
        documents: None,
    }
}

/// `expandSaveTemplate(t, ctx)` as text (None = null).
fn expand(t: &str, ctx: &SaveContext) -> Option<String> {
    expand_save_template(t, ctx).map(|p| p.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------------------------------------------
// expandSaveTemplate

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn expands_environment_variables() {
    let ctx = static_ctx();
    assert_eq!(
        expand("%LOCALAPPDATA%\\Zelda64Recompiled\\saves", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\Local\\Zelda64Recompiled\\saves")
    );
    assert_eq!(
        expand("%APPDATA%/sm64/saves/", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\Roaming\\sm64\\saves")
    );
    assert_eq!(
        expand("%USERPROFILE%\\Saved Games\\X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\Saved Games\\X")
    );
    assert_eq!(
        expand("%HOME%/X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\X")
    );
    assert_eq!(
        expand("%Documents%/My Games/Foo", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\Documents\\My Games\\Foo")
    );
    assert_eq!(
        expand("$HOME/Foo", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\Foo")
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn expands_recomplauncher_placeholders() {
    let ctx = static_ctx();
    assert_eq!(
        expand("{install}/saves", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\saves")
    );
    assert_eq!(
        expand("{install}", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64")
    );
    assert_eq!(
        expand("{local}/Zelda64Recompiled/saves", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\Local\\Zelda64Recompiled\\saves")
    );
    assert_eq!(
        expand("{config}/X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\Roaming\\X")
    );
    assert_eq!(
        expand(
            "{documents}/X",
            &SaveContext {
                documents: Some(PathBuf::from("E:\\OneDrive\\Docs")),
                ..static_ctx()
            }
        )
        .as_deref(),
        Some("E:\\OneDrive\\Docs\\X")
    );
    assert_eq!(
        expand("{home}/X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\X")
    );
    assert_eq!(
        expand("{savedgames}/X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\Saved Games\\X")
    );
    assert_eq!(
        expand("{LocalLow}/Dev/X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\LocalLow\\Dev\\X")
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn treats_game_folder_and_relative_paths_as_inside_the_install() {
    let ctx = static_ctx();
    assert_eq!(
        expand("<game folder>/saves", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\saves")
    );
    assert_eq!(
        expand("<install dir>\\save", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\save")
    );
    assert_eq!(
        expand("saves", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\saves")
    );
    assert_eq!(
        expand("./saves/slot", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\saves\\slot")
    );
    assert_eq!(
        expand("C:\\Users\\<username>\\X", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\X")
    );
    assert_eq!(expand("~/X", &ctx).as_deref(), Some("C:\\Users\\Ann\\X"));
    assert_eq!(
        expand("Documents/My Games/Foo", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\Documents\\My Games\\Foo")
    );
    assert_eq!(
        expand("AppData/Roaming/Foo", &ctx).as_deref(),
        Some("C:\\Users\\Ann\\AppData\\Roaming\\Foo")
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn drops_a_trailing_wildcard_part() {
    let ctx = static_ctx();
    assert_eq!(
        expand("{install}/save/*.sav", &ctx).as_deref(),
        Some("D:\\Games\\Recompilations\\Zelda64\\save")
    );
    assert_eq!(expand("*.sav", &ctx), None);
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn rejects_prose_unknown_variables_escapes_and_non_windows_paths() {
    let ctx = static_ctx();
    assert_eq!(expand("", &ctx), None);
    assert_eq!(expand("In the same folder as the executable", &ctx), None);
    assert_eq!(expand("%WEIRDVAR%/x", &ctx), None);
    assert_eq!(expand("$XDG_DATA_HOME/x", &ctx), None);
    assert_eq!(expand("{nope}/x", &ctx), None);
    assert_eq!(expand("<some other thing>/x", &ctx), None);
    assert_eq!(expand("../../Windows", &ctx), None);
    assert_eq!(expand("{install}/../../x", &ctx), None);
    assert_eq!(expand("/home/user/.local/share/x", &ctx), None);
    assert_eq!(expand("foo/{install}/x", &ctx), None);
    assert_eq!(expand("line one\nline two", &ctx), None);
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn keeps_absolute_windows_paths() {
    assert_eq!(
        expand("E:\\Saves\\Game", &static_ctx()).as_deref(),
        Some("E:\\Saves\\Game")
    );
}

// ---------------------------------------------------------------------------------------------------------------
// toSaveTemplate

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn uses_the_longest_base_and_round_trips() {
    let ctx = static_ctx();
    let cases: [(&str, &str); 9] = [
        (
            "C:\\Users\\Ann\\AppData\\Local\\Zelda64Recompiled\\saves",
            "{local}/Zelda64Recompiled/saves",
        ),
        ("C:\\Users\\Ann\\AppData\\Roaming\\sm64", "{config}/sm64"),
        (
            "C:\\Users\\Ann\\Documents\\My Games\\X",
            "{documents}/My Games/X",
        ),
        ("C:\\Users\\Ann\\Saved Games\\X", "{savedgames}/X"),
        (
            "C:\\Users\\Ann\\AppData\\LocalLow\\Dev\\X",
            "{locallow}/Dev/X",
        ),
        ("C:\\Users\\Ann\\Elsewhere", "{home}/Elsewhere"),
        (
            "D:\\Games\\Recompilations\\Zelda64\\saves",
            "{install}/saves",
        ),
        ("D:\\Games\\Recompilations\\Zelda64", "{install}"),
        ("E:\\Other\\Place", "E:/Other/Place"),
    ];
    for (real, template) in cases {
        assert_eq!(to_save_template(real, &ctx), template);
        assert_eq!(expand(template, &ctx).as_deref(), Some(real));
    }
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn prefers_install_when_the_install_lives_under_appdata() {
    let ctx = SaveContext {
        install: PathBuf::from("C:\\Users\\Ann\\AppData\\Roaming\\PlayOut\\Recompilations\\Z"),
        ..static_ctx()
    };
    assert_eq!(
        to_save_template(
            "C:\\Users\\Ann\\AppData\\Roaming\\PlayOut\\Recompilations\\Z\\save",
            &ctx
        ),
        "{install}/save"
    );
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn is_case_insensitive_about_the_base() {
    assert_eq!(
        to_save_template("c:\\users\\ann\\appdata\\local\\X", &static_ctx()),
        "{local}/X"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// isSafeSaveRoot

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn refuses_broad_folders_and_the_install() {
    let ctx = static_ctx();
    let folders = static_folders();
    let app_data = folders.app_data.to_string_lossy().into_owned();
    let local_app_data = folders.local_app_data.to_string_lossy().into_owned();
    let install = ctx.install.to_string_lossy().into_owned();
    for p in [
        "C:\\",
        "D:\\",
        "C:\\Users",
        PROFILE,
        app_data.as_str(),
        local_app_data.as_str(),
        "C:\\Users\\Ann\\AppData",
        "C:\\Users\\Ann\\Documents",
        "C:\\Users\\Ann\\Documents\\My Games",
        "C:\\Users\\Ann\\Saved Games",
        "C:\\Program Files",
        install.as_str(),
        "D:\\Games",
        "relative\\path",
    ] {
        assert!(!is_safe_save_root(p, &ctx), "{p}");
    }
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn accepts_a_game_folder() {
    let ctx = static_ctx();
    assert!(is_safe_save_root(
        "C:\\Users\\Ann\\AppData\\Local\\Zelda64Recompiled",
        &ctx
    ));
    assert!(is_safe_save_root(
        "D:\\Games\\Recompilations\\Zelda64\\saves",
        &ctx
    ));
}

// ---------------------------------------------------------------------------------------------------------------
// nameTokens / looksLikeSave

#[test]
fn skips_generic_words() {
    let mut expected = vec![
        "thelegendofzeldamajorasmask",
        "majoras",
        "mask",
        "zelda",
        "zelda64recompiled",
    ];
    expected.sort();
    assert_eq!(
        name_tokens(&["Zelda 64: Recompiled", "The Legend of Zelda: Majora's Mask"]),
        expected
    );
}

#[test]
fn filters_save_looking_files() {
    assert!(looks_like_save("slot1.sav", 1000));
    assert!(looks_like_save("save.bin", 1000));
    assert!(!looks_like_save("track.bin", 20 * 1024 * 1024));
    assert!(!looks_like_save("huge.sav", 65 * 1024 * 1024));
    assert!(!looks_like_save("settings.ini", 10));
    assert!(!looks_like_save("game.cfg", 10));
    assert!(!looks_like_save("log.txt", 10));
    assert!(!looks_like_save("crash-123.json", 10));
    assert!(!looks_like_save("x.exe", 10));
}

// ---------------------------------------------------------------------------------------------------------------
// On disk

/// What the TS `beforeEach` sets up: a temp folder with a profile's folders and an install holding three release
/// files (removed with the fixture).
struct Fx {
    tmp: TempDir,
    folders: KnownFolders,
    install: PathBuf,
    ctx: SaveContext,
}

impl Fx {
    async fn new() -> Fx {
        let tmp = tempfile::Builder::new()
            .prefix("playout-saves-")
            .tempdir()
            .expect("a temp dir");
        let root = tmp.path().to_path_buf();
        let profile = root.join("Users").join("Ann");
        let folders = KnownFolders {
            app_data: profile.join("AppData").join("Roaming"),
            local_app_data: profile.join("AppData").join("Local"),
            program_data: root.join("ProgramData"),
            program_files: root.join("Program Files"),
            program_files_x86: root.join("Program Files (x86)"),
            public_dir: root.join("Users").join("Public"),
            user_profile: profile,
            system_drive: "C:".to_string(),
        };
        let install = root.join("Recompilations").join("Zelda64");
        let ctx = SaveContext {
            install: install.clone(),
            folders: folders.clone(),
            documents: None,
        };
        tokio::fs::create_dir_all(&install).await.expect("mkdir");
        write(install.join("Zelda64Recompiled.exe"), "exe").await;
        write(install.join("assets").join("data.bin"), "data").await;
        write(install.join("readme.txt"), "hi").await;
        Fx {
            tmp,
            folders,
            install,
            ctx,
        }
    }

    fn tmp(&self) -> &Path {
        self.tmp.path()
    }

    fn installed(&self) -> InstalledRecomp {
        installed(&self.install)
    }

    async fn snapshot(&self) -> super::saves::SaveSnapshot {
        snapshot_save_candidates(&entry(), &self.installed(), &self.folders, None).await
    }

    async fn find_paths(&self, exclude: Option<Vec<PathBuf>>) -> Vec<PathBuf> {
        find_save_folders(
            &entry(),
            &self.installed(),
            &self.ctx,
            FindSaveFoldersOptions { exclude },
        )
        .await
        .into_iter()
        .map(|f| f.path)
        .collect()
    }
}

fn entry() -> RecompEntry {
    serde_json::from_value(json!({
        "id": "github:mr-wiseguy/zelda64recomp",
        "name": "Zelda 64: Recompiled",
        "game": "The Legend of Zelda: Majora's Mask",
        "systemId": "n64",
        "console": "Nintendo 64",
        "host": "github",
        "repo": "Mr-Wiseguy/Zelda64Recomp",
        "repoUrl": "https://github.com/Mr-Wiseguy/Zelda64Recomp",
        "author": "Mr-Wiseguy",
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
        "sources": ["decomp-buddy"]
    }))
    .expect("a recompilation entry")
}

fn entry_with_saves(save_paths: &[&str]) -> RecompEntry {
    RecompEntry {
        save_paths: strings(save_paths),
        ..entry()
    }
}

fn installed(install: &Path) -> InstalledRecomp {
    serde_json::from_value(json!({
        "id": "github:mr-wiseguy/zelda64recomp",
        "dir": install.to_string_lossy(),
        "tag": "v1.2.0",
        "asset": "a.zip",
        "downloadBytes": 1,
        "diskBytes": null,
        "sha256": "",
        "verified": "unverified",
        "exe": "Zelda64Recompiled.exe",
        "installedAt": "",
        "updatedAt": "",
        "releaseFiles": ["zelda64recompiled.exe", "assets/data.bin", "readme.txt"],
        "autoUpdate": false,
        "gameFiles": {},
        "savePaths": [],
        "saveSource": null,
        "cloud": {
            "enabled": false,
            "syncedHash": null,
            "localHash": null,
            "syncedAt": null,
            "pending": false,
            "error": null,
            "conflict": null
        },
        "prevTag": null
    }))
    .expect("an installed recompilation")
}

fn installed_with_saves(
    install: &Path,
    source: RecompSaveSource,
    save_paths: &[&str],
) -> InstalledRecomp {
    InstalledRecomp {
        save_source: Some(source),
        save_paths: strings(save_paths),
        ..installed(install)
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn resolved(paths: &[&str], source: Option<RecompSaveSource>) -> ResolvedSavePaths {
    ResolvedSavePaths {
        paths: strings(paths),
        source,
    }
}

async fn write(p: impl AsRef<Path>, content: impl AsRef<[u8]>) {
    let p = p.as_ref();
    if let Some(parent) = p.parent() {
        tokio::fs::create_dir_all(parent).await.expect("mkdir");
    }
    tokio::fs::write(p, content).await.expect("written");
}

/// A path under `base`: `join(base, ...parts)`.
fn under(base: &Path, parts: &[&str]) -> PathBuf {
    let mut out = base.to_path_buf();
    for part in parts {
        out.push(part);
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// snapshotSaveCandidates + detectSaveFolders

#[tokio::test]
async fn finds_a_new_save_folder_under_appdata_named_like_the_game() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    write(under(local, &["Zelda64Recompiled", "config.ini"]), "a").await;
    write(under(local, &["SomethingElse", "x.sav"]), "a").await;
    let before = fx.snapshot().await;
    assert!(before.roots.contains(&local.join("Zelda64Recompiled")));
    assert!(!before.roots.contains(&local.join("SomethingElse")));
    // Play: a save appears, the config changes (not a save), an unrelated folder changes (not watched).
    write(
        under(local, &["Zelda64Recompiled", "saves", "file1.bin"]),
        "save",
    )
    .await;
    write(
        under(local, &["Zelda64Recompiled", "config.ini"]),
        "b-changed",
    )
    .await;
    write(under(local, &["SomethingElse", "x.sav"]), "changed").await;
    let after = fx.snapshot().await;
    assert_eq!(
        detect_save_folders(&before, &after, &fx.installed(), &fx.ctx),
        vec!["{local}/Zelda64Recompiled"]
    );
}

#[tokio::test]
async fn finds_a_save_in_the_install_folder_and_ignores_release_files_mods_logs_and_program_folders(
) {
    let fx = Fx::new().await;
    let install = &fx.install;
    let before = fx.snapshot().await;
    write(under(install, &["saves", "slot1.sav"]), "save").await;
    write(under(install, &["assets", "data.bin"]), "data-modified").await; // release file
    write(under(install, &["mods", "m.sav"]), "mod").await;
    write(under(install, &["logs", "today.dat"]), "log").await;
    write(under(install, &["runtime", "java.dll"]), "dll").await;
    write(under(install, &["runtime", "state.dat"]), "x").await;
    write(install.join("top.sav"), "x").await;
    let after = fx.snapshot().await;
    assert_eq!(
        detect_save_folders(&before, &after, &fx.installed(), &fx.ctx),
        vec!["{install}/saves", "{install}/top.sav"]
    );
}

#[tokio::test]
async fn finds_nothing_when_nothing_changed() {
    let fx = Fx::new().await;
    write(under(&fx.install, &["saves", "slot1.sav"]), "save").await;
    let before = fx.snapshot().await;
    let after = fx.snapshot().await;
    assert_eq!(
        detect_save_folders(&before, &after, &fx.installed(), &fx.ctx),
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn looks_in_documents_my_games_and_saved_games() {
    let fx = Fx::new().await;
    let profile = &fx.folders.user_profile;
    tokio::fs::create_dir_all(under(profile, &["Documents", "My Games", "MajorasMask"]))
        .await
        .expect("mkdir");
    tokio::fs::create_dir_all(under(profile, &["Saved Games", "Zelda64"]))
        .await
        .expect("mkdir");
    let before = fx.snapshot().await;
    write(
        under(profile, &["Documents", "My Games", "MajorasMask", "a.sav"]),
        "x",
    )
    .await;
    write(under(profile, &["Saved Games", "Zelda64", "b.sav"]), "x").await;
    let after = fx.snapshot().await;
    assert_eq!(
        detect_save_folders(&before, &after, &fx.installed(), &fx.ctx),
        vec!["{documents}/My Games/MajorasMask", "{savedgames}/Zelda64"]
    );
}

// ---------------------------------------------------------------------------------------------------------------
// findSaveFolders

#[tokio::test]
async fn finds_a_folder_named_like_the_game_that_holds_saves_in_the_usual_places() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    let roaming = &fx.folders.app_data;
    write(
        under(local, &["Zelda64Recompiled", "saves", "file1.bin"]),
        "save",
    )
    .await;
    write(under(local, &["SomethingElse", "x.sav"]), "not this game").await;
    // Named like it but nothing save-like (only logs and pictures): not a save folder.
    write(under(roaming, &["Zelda64", "logs", "today.log"]), "log").await;
    write(under(roaming, &["Zelda64", "shot.png"]), "png").await;
    assert_eq!(
        fx.find_paths(None).await,
        vec![local.join("Zelda64Recompiled")]
    );
}

#[tokio::test]
async fn looks_into_documents_my_games_saved_games_locallow_and_its_company_folders_and_the_install(
) {
    let fx = Fx::new().await;
    let profile = &fx.folders.user_profile;
    let docs = profile.join("Documents");
    write(under(&docs, &["My Games", "MajorasMask", "a.sav"]), "x").await;
    write(under(profile, &["Saved Games", "Zelda64", "b.sav"]), "x").await;
    write(
        under(
            profile,
            &["AppData", "LocalLow", "Studio", "Zelda64", "c.dat"],
        ),
        "x",
    )
    .await;
    write(under(&fx.install, &["savedata", "slot.sav"]), "x").await;
    let mut found = fx.find_paths(None).await;
    found.sort();
    let mut expected = vec![
        under(&docs, &["My Games", "MajorasMask"]),
        under(profile, &["Saved Games", "Zelda64"]),
        under(profile, &["AppData", "LocalLow", "Studio", "Zelda64"]),
        fx.install.join("savedata"),
    ];
    expected.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn names_the_best_candidate_first() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    let profile = &fx.folders.user_profile;
    write(under(local, &["Zelda64Recompiled", "a.sav"]), "x").await;
    write(under(local, &["Zelda64Recompiled", "b.sav"]), "x").await;
    write(under(profile, &["Saved Games", "Zelda64", "c.sav"]), "x").await;
    assert_eq!(
        fx.find_paths(None).await,
        vec![
            local.join("Zelda64Recompiled"),
            under(profile, &["Saved Games", "Zelda64"]),
        ]
    );
}

#[tokio::test]
async fn never_offers_program_folders_release_folders_other_programs_or_excluded_folders() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    let roaming = &fx.folders.app_data;
    // A program folder named like the game (another install).
    write(under(local, &["Zelda64Launcher", "tool.exe"]), "MZ").await;
    write(under(local, &["Zelda64Launcher", "state.dat"]), "x").await;
    // An install folder holding release files.
    write(under(&fx.install, &["saves", "slot.sav"]), "x").await;
    let rec = InstalledRecomp {
        release_files: strings(&["zelda64recompiled.exe", "saves/default.sav"]),
        ..fx.installed()
    };
    // Another program's data named like the game.
    write(under(roaming, &["Microsoft", "x.sav"]), "x").await;
    // PlayOut's own folder (excluded by the caller).
    let own = roaming.join("Zelda64 Saves Copy");
    write(own.join("a.sav"), "x").await;
    let found = find_save_folders(
        &entry(),
        &rec,
        &fx.ctx,
        FindSaveFoldersOptions {
            exclude: Some(vec![own]),
        },
    )
    .await;
    assert_eq!(found, vec![]);
}

#[tokio::test]
async fn marks_only_whole_name_matches_and_install_save_folders_as_strong() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    let roaming = &fx.folders.app_data;
    let profile = &fx.folders.user_profile;
    // Named like the program / repository (whole name, or starting with it).
    write(under(local, &["Zelda64Recompiled", "a.sav"]), "x").await;
    write(under(roaming, &["Zelda64RecompData", "b.sav"]), "x").await;
    // Sharing only a word with the game ("majoras", "zelda64" is the repo's word, not its whole name).
    write(under(roaming, &["MajorasMaskFanGame", "c.sav"]), "x").await;
    write(under(profile, &["Saved Games", "Zelda64", "d.sav"]), "x").await;
    write(under(&fx.install, &["savedata", "slot.sav"]), "x").await;
    let found = find_save_folders(
        &entry(),
        &fx.installed(),
        &fx.ctx,
        FindSaveFoldersOptions::default(),
    )
    .await;
    let strong: IndexMap<PathBuf, bool> = found.into_iter().map(|f| (f.path, f.strong)).collect();
    let expected: IndexMap<PathBuf, bool> = [
        (local.join("Zelda64Recompiled"), true),
        (roaming.join("Zelda64RecompData"), true),
        (roaming.join("MajorasMaskFanGame"), false),
        (under(profile, &["Saved Games", "Zelda64"]), false),
        (fx.install.join("savedata"), true),
    ]
    .into_iter()
    .collect();
    // `toEqual` on objects: the same keys and values, in any order.
    assert_eq!(strong.len(), expected.len());
    for (path, is_strong) in &expected {
        assert_eq!(strong.get(path), Some(is_strong), "{}", path.display());
    }
}

#[tokio::test]
async fn another_game_sharing_a_word_stardewvalley_for_star_fox_64_is_found_but_never_strong() {
    let fx = Fx::new().await;
    let roaming = &fx.folders.app_data;
    write(
        under(roaming, &["StardewValley", "Saves", "Farm_1", "Farm_1"]),
        "x".repeat(64),
    )
    .await;
    write(
        under(roaming, &["StardewValley", "Saves", "Farm_1", "x.sav"]),
        "x",
    )
    .await;
    let found = find_save_folders(
        &RecompEntry {
            name: "Starship".to_string(),
            game: "Star Fox 64".to_string(),
            repo: "sonicdcer/Starship".to_string(),
            ..entry()
        },
        &InstalledRecomp {
            exe: Some("Starship.exe".to_string()),
            release_files: vec![],
            ..fx.installed()
        },
        &fx.ctx,
        FindSaveFoldersOptions::default(),
    )
    .await;
    assert_eq!(
        found
            .into_iter()
            .map(|f| (f.path, f.strong))
            .collect::<Vec<_>>(),
        vec![(roaming.join("StardewValley"), false)]
    );
}

#[tokio::test]
async fn skips_a_folder_with_too_many_files_to_be_just_saves() {
    let fx = Fx::new().await;
    let big = fx.folders.local_app_data.join("Zelda64Recompiled");
    tokio::fs::create_dir_all(&big).await.expect("mkdir");
    for i in 0..=FIND_MAX_FILES {
        tokio::fs::write(big.join(format!("{i}.sav")), "x")
            .await
            .expect("written");
    }
    assert_eq!(fx.find_paths(None).await, Vec::<PathBuf>::new());
}

// ---------------------------------------------------------------------------------------------------------------
// resolveSavePaths

#[tokio::test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
async fn uses_the_users_folders_first() {
    let fx = Fx::new().await;
    write(
        fx.install.join("recomplauncher.json"),
        json!({ "saves": ["{install}/dev"] }).to_string(),
    )
    .await;
    let r = resolve_save_paths(
        &entry_with_saves(&["%LOCALAPPDATA%\\Zelda64Recompiled\\saves"]),
        &installed_with_saves(&fx.install, RecompSaveSource::User, &["{install}/mine"]),
        &fx.ctx,
    )
    .await;
    assert_eq!(
        r,
        resolved(&["{install}/mine"], Some(RecompSaveSource::User))
    );
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
async fn then_the_developer_profile_then_the_catalog_then_detected() {
    let fx = Fx::new().await;
    let e = entry_with_saves(&[
        "%LOCALAPPDATA%\\Zelda64Recompiled\\saves",
        "prose that is not a path at all",
    ]);
    let detected = installed_with_saves(
        &fx.install,
        RecompSaveSource::Detected,
        &["{install}/found"],
    );
    assert_eq!(
        resolve_save_paths(&e, &detected, &fx.ctx).await,
        resolved(
            &["%LOCALAPPDATA%\\Zelda64Recompiled\\saves"],
            Some(RecompSaveSource::Catalog)
        )
    );
    write(
        fx.install.join("recomplauncher.json"),
        json!({
            "format": 1,
            "saves": ["{local}/Zelda64Recompiled/saves", { "path": "{install}/s2", "platform": "linux" }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(
        resolve_save_paths(&e, &detected, &fx.ctx).await,
        resolved(
            &["{local}/Zelda64Recompiled/saves"],
            Some(RecompSaveSource::Developer)
        )
    );
    tokio::fs::remove_file(fx.install.join("recomplauncher.json"))
        .await
        .expect("removed");
    assert_eq!(
        resolve_save_paths(&entry(), &detected, &fx.ctx).await,
        resolved(&["{install}/found"], Some(RecompSaveSource::Detected))
    );
    assert_eq!(
        resolve_save_paths(&entry(), &fx.installed(), &fx.ctx).await,
        resolved(&[], None)
    );
}

#[tokio::test]
async fn drops_unsafe_folders_the_install_itself_a_known_folder() {
    let fx = Fx::new().await;
    let r = resolve_save_paths(
        &entry_with_saves(&["{install}", "%APPDATA%", "{local}/Zelda64Recompiled"]),
        &fx.installed(),
        &fx.ctx,
    )
    .await;
    assert_eq!(
        r,
        resolved(
            &["{local}/Zelda64Recompiled"],
            Some(RecompSaveSource::Catalog)
        )
    );
    assert_eq!(
        expand_save_paths(&r.paths, &fx.ctx),
        vec![fx.folders.local_app_data.join("Zelda64Recompiled")]
    );
}

#[tokio::test]
async fn reads_a_corrupt_developer_profile_as_nothing() {
    let fx = Fx::new().await;
    write(fx.install.join("recomplauncher.json"), "{nope").await;
    assert_eq!(
        read_developer_saves(&fx.install).await,
        Vec::<String>::new()
    );
}

// ---------------------------------------------------------------------------------------------------------------
// hashSaves

#[tokio::test]
async fn is_content_based_order_independent_and_null_when_empty() {
    let fx = Fx::new().await;
    let a = fx.tmp().join("a");
    let b = fx.tmp().join("b");
    assert_eq!(
        hash_saves(std::slice::from_ref(&a))
            .await
            .expect("hashed")
            .hash,
        None
    );
    write(under(&a, &["x", "one.sav"]), "1").await;
    write(a.join("two.sav"), "2").await;
    let h1 = hash_saves(std::slice::from_ref(&a)).await.expect("hashed");
    assert_eq!(
        h1.files.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(),
        vec!["two.sav", "x/one.sav"]
    );
    let hash = h1.hash.clone().expect("a hash");
    assert_eq!(hash.len(), 64);
    assert!(hash
        .chars()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    // Same content elsewhere, written in another order, later: same hash.
    write(b.join("two.sav"), "2").await;
    write(under(&b, &["x", "one.sav"]), "1").await;
    assert_eq!(
        hash_saves(std::slice::from_ref(&b))
            .await
            .expect("hashed")
            .hash,
        h1.hash
    );
    // Content change → different; root index matters.
    write(b.join("two.sav"), "3").await;
    assert_ne!(
        hash_saves(std::slice::from_ref(&b))
            .await
            .expect("hashed")
            .hash,
        h1.hash
    );
    assert_ne!(
        hash_saves(&[fx.tmp().join("none"), a.clone()])
            .await
            .expect("hashed")
            .hash,
        h1.hash
    );
}

#[tokio::test]
async fn accepts_a_single_file_as_a_root() {
    let fx = Fx::new().await;
    let f = fx.tmp().join("game.sav");
    write(&f, "save").await;
    let h = hash_saves(std::slice::from_ref(&f)).await.expect("hashed");
    assert_eq!(h.files.len(), 1);
    assert_eq!(h.files[0].rel, "game.sav");
    assert_eq!(h.files[0].root, 0);
    assert_eq!(h.files[0].size, 4);
}

// ---------------------------------------------------------------------------------------------------------------
// isPlausibleSaveFolder

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn accepts_a_named_folder_under_the_save_places_or_inside_the_install() {
    let ctx = static_ctx();
    for p in [
        "C:\\Users\\Ann\\AppData\\Local\\Zelda64Recompiled\\saves",
        "C:\\Users\\Ann\\AppData\\Roaming\\SM64",
        "C:\\Users\\Ann\\AppData\\LocalLow\\Dev\\Game",
        "C:\\Users\\Ann\\Documents\\My Games\\Zelda",
        "C:\\Users\\Ann\\Documents\\Zelda",
        "C:\\Users\\Ann\\Saved Games\\Zelda",
        "D:\\Games\\Recompilations\\Zelda64\\saves",
    ] {
        assert!(is_plausible_save_folder(p, &ctx), "{p}");
    }
}

#[test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
fn refuses_dot_folders_the_start_menu_other_programs_windows_and_other_places() {
    let ctx = static_ctx();
    for p in [
        "C:\\Users\\Ann\\.ssh",
        "C:\\Users\\Ann\\.aws",
        "C:\\Users\\Ann\\Desktop",
        "C:\\Users\\Ann\\AppData\\Roaming\\Microsoft\\Windows\\Start Menu\\Programs\\Startup",
        "C:\\Users\\Ann\\AppData\\Local\\Google\\Chrome\\User Data",
        "C:\\Users\\Ann\\AppData\\Roaming\\PlayOut",
        "C:\\Users\\Ann\\AppData\\Local\\Game\\.secrets",
        "C:\\Windows\\Fonts",
        "E:\\Anything",
        "\\\\server\\share\\saves",
    ] {
        assert!(!is_plausible_save_folder(p, &ctx), "{p}");
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Save folders that would hold game data or private files

#[tokio::test]
async fn detects_a_save_next_to_release_files_as_the_narrowest_folder_without_them_or_the_file() {
    let fx = Fx::new().await;
    let before = fx.snapshot().await;
    write(under(&fx.install, &["assets", "slot1.sav"]), "save").await; // assets/ ships data.bin
    write(
        under(&fx.install, &["assets", "saves", "slot2.sav"]),
        "save",
    )
    .await;
    let after = fx.snapshot().await;
    assert_eq!(
        detect_save_folders(&before, &after, &fx.installed(), &fx.ctx),
        vec!["{install}/assets/saves", "{install}/assets/slot1.sav"]
    );
}

#[tokio::test]
#[cfg_attr(not(windows), ignore = "Windows paths")]
async fn drops_catalog_and_developer_folders_outside_the_save_places_or_holding_release_files() {
    let fx = Fx::new().await;
    let bad = [
        "~/.ssh",
        "AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup",
        "C:\\Windows\\Fonts",
        "{config}/PlayOut",
        "{install}/assets",
        "{home}/Desktop",
    ];
    assert_eq!(
        resolve_save_paths(&entry_with_saves(&bad), &fx.installed(), &fx.ctx).await,
        resolved(&[], None)
    );
    let mut with_good = bad.to_vec();
    with_good.push("{local}/Zelda64Recompiled/saves");
    let r = resolve_save_paths(&entry_with_saves(&with_good), &fx.installed(), &fx.ctx).await;
    assert_eq!(
        r,
        resolved(
            &["{local}/Zelda64Recompiled/saves"],
            Some(RecompSaveSource::Catalog)
        )
    );
    write(
        fx.install.join("recomplauncher.json"),
        json!({ "saves": bad }).to_string(),
    )
    .await;
    assert_eq!(
        resolve_save_paths(&entry(), &fx.installed(), &fx.ctx)
            .await
            .source,
        None
    );
    // An older detection that picked a folder holding release files is not used either.
    let detected = installed_with_saves(
        &fx.install,
        RecompSaveSource::Detected,
        &["{install}/assets"],
    );
    assert_eq!(
        resolve_save_paths(&entry(), &detected, &fx.ctx).await,
        resolved(&[], None)
    );
}

#[tokio::test]
async fn still_honours_the_users_own_folder_choice() {
    let fx = Fx::new().await;
    let r = resolve_save_paths(
        &entry(),
        &installed_with_saves(&fx.install, RecompSaveSource::User, &["{install}/assets"]),
        &fx.ctx,
    )
    .await;
    assert_eq!(
        r,
        resolved(&["{install}/assets"], Some(RecompSaveSource::User))
    );
}

// ---------------------------------------------------------------------------------------------------------------
// OneDrive placeholders (listed as links, regular files to lstat)

/// Make folder listings report the entries named `names` as links, the way Windows lists OneDrive placeholders
/// (cloud files, hydrated or not): every reparse point is a link to readdir, while lstat shows the regular file or
/// folder. Undone when the guard is dropped (the TS `mockRestore`).
struct Placeholders;

fn as_placeholders(names: &[&str]) -> Placeholders {
    LISTED_AS_LINKS.with(|listed| *listed.borrow_mut() = strings(names));
    Placeholders
}

impl Drop for Placeholders {
    fn drop(&mut self) {
        LISTED_AS_LINKS.with(|listed| listed.borrow_mut().clear());
    }
}

/// A link to the folder `target` at `link`: a junction on Windows (no privilege needed), a symlink elsewhere.
fn link_folder(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("mklink ran");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).expect("a symlink");
    }
}

#[tokio::test]
async fn list_save_files_lists_placeholder_files_and_walks_placeholder_folders() {
    let fx = Fx::new().await;
    let root = fx.folders.local_app_data.join("Zelda64Recompiled");
    write(root.join("a.sav"), "a").await;
    write(under(&root, &["slots", "b.sav"]), "b").await;
    let _spy = as_placeholders(&["a.sav", "slots"]);
    let listed = list_save_files(std::slice::from_ref(&root))
        .await
        .expect("listed");
    assert_eq!(
        listed.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(),
        vec!["a.sav", "slots/b.sav"]
    );
}

#[tokio::test]
async fn list_save_files_still_skips_real_links_junctions() {
    let fx = Fx::new().await;
    let root = fx.folders.local_app_data.join("Zelda64Recompiled");
    write(root.join("a.sav"), "a").await;
    write(under(fx.tmp(), &["elsewhere", "big.dat"]), "x").await;
    link_folder(&fx.tmp().join("elsewhere"), &root.join("linked"));
    let listed = list_save_files(std::slice::from_ref(&root))
        .await
        .expect("listed");
    assert_eq!(
        listed.iter().map(|f| f.rel.as_str()).collect::<Vec<_>>(),
        vec!["a.sav"]
    );
}

#[tokio::test]
async fn a_session_snapshot_sees_placeholder_saves() {
    let fx = Fx::new().await;
    write(under(&fx.install, &["saves", "slot1.sav"]), "save").await;
    let _spy = as_placeholders(&["saves"]);
    let snap = fx.snapshot().await;
    assert!(snap
        .files
        .contains_key(&under(&fx.install, &["saves", "slot1.sav"])));
}

#[tokio::test]
async fn find_save_folders_finds_a_placeholder_save_folder_and_counts_its_placeholder_saves() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    write(
        under(local, &["Zelda64Recompiled", "saves", "file1.bin"]),
        "save",
    )
    .await;
    let _spy = as_placeholders(&["Zelda64Recompiled", "saves", "file1.bin"]);
    let found = find_save_folders(
        &entry(),
        &fx.installed(),
        &fx.ctx,
        FindSaveFoldersOptions::default(),
    )
    .await;
    assert_eq!(
        found
            .into_iter()
            .map(|f| (f.path, f.saves))
            .collect::<Vec<_>>(),
        vec![(local.join("Zelda64Recompiled"), 1)]
    );
}

#[tokio::test]
async fn a_session_snapshot_walks_a_placeholder_save_folder_under_appdata() {
    let fx = Fx::new().await;
    let local = &fx.folders.local_app_data;
    write(
        under(local, &["Zelda64Recompiled", "saves", "file1.bin"]),
        "save",
    )
    .await;
    let _spy = as_placeholders(&["Zelda64Recompiled"]);
    let snap = fx.snapshot().await;
    assert!(snap.roots.contains(&local.join("Zelda64Recompiled")));
}
