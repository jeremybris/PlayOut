//! Port of `src/main/pc-saves/folders.test.ts`.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::folders::{check_save_folder, refuse_path, OtherSaveFolder, SaveFolderRules};
use crate::util::paths::KnownFolders;

struct Fixture {
    /// Removes the folder when the test ends (the TS `afterEach`).
    _tmp: TempDir,
    root: PathBuf,
    folders: KnownFolders,
    rules: SaveFolderRules,
}

impl Fixture {
    fn documents(&self) -> &Path {
        self.rules.documents.as_deref().expect("documents")
    }
}

/// The TS `beforeEach`.
fn setup() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-pcsaves-folders-")
        .tempdir()
        .expect("a temp folder");
    // The real path: the temp folder may be named through a short (8.3) name or a link, and a save folder reached
    // through another name than its own is refused.
    let root = dunce_canonicalize(tmp.path());
    let profile = root.join("Users").join("me");
    let folders = KnownFolders {
        user_profile: profile.clone(),
        app_data: profile.join("AppData").join("Roaming"),
        local_app_data: profile.join("AppData").join("Local"),
        program_data: root.join("ProgramData"),
        program_files: root.join("Program Files"),
        program_files_x86: root.join("Program Files (x86)"),
        public_dir: root.join("Users").join("Public"),
        system_drive: root.to_string_lossy().into_owned(),
    };
    let rules = SaveFolderRules {
        folders: folders.clone(),
        documents: Some(profile.join("Documents")),
        install: Some(root.join("Games").join("Hollow")),
        exe_path: Some(root.join("Games").join("Hollow").join("Hollow.exe")),
        own: vec![
            root.join("Emulation"),
            root.join("PlayOutData"),
            root.join("PlayOut").join("Emulators"),
        ],
        others: vec![OtherSaveFolder {
            title: "Other Game".to_string(),
            folder: folders.app_data.join("Other").join("saves"),
        }],
    };
    Fixture {
        _tmp: tmp,
        root,
        folders,
        rules,
    }
}

/// `canonicalize` without the `\\?\` prefix Windows adds.
fn dunce_canonicalize(path: &Path) -> PathBuf {
    let real = std::fs::canonicalize(path).expect("the temp folder's real path");
    let text = real.to_string_lossy().into_owned();
    match text.strip_prefix("\\\\?\\") {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => real,
    }
}

/// `fs.symlink(target, link, 'junction')`: a junction on Windows, a symbolic link elsewhere.
fn junction(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdout(std::process::Stdio::null())
            .status()
            .expect("cmd runs");
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).expect("a symbolic link");
    }
}

fn mkdirp(dir: &Path) {
    std::fs::create_dir_all(dir).expect("a folder");
}

fn write(file: &Path, text: &str) {
    std::fs::write(file, text).expect("a file");
}

/// A file of `megabytes` MB that takes no room on the disk (`open` + `truncate`).
fn sparse_file(file: &Path, megabytes: u64) {
    let handle = std::fs::File::create(file).expect("a file");
    handle
        .set_len(megabytes * 1024 * 1024)
        .expect("the file's size");
}

fn refused(path: impl AsRef<Path>, rules: &SaveFolderRules) -> String {
    let path = path.as_ref();
    refuse_path(path, rules).unwrap_or_else(|| panic!("{} was not refused", path.display()))
}

async fn check_error(path: &Path, rules: &SaveFolderRules) -> String {
    match check_save_folder(path, rules).await {
        Ok(_) => panic!("{} was not refused", path.display()),
        Err(err) => err.to_string(),
    }
}

// --- refusePath ---------------------------------------------------------------------------------------------------

#[test]
fn accepts_a_games_own_save_folder_under_appdata_documents_my_games_or_saved_games() {
    let fx = setup();
    for p in [
        fx.folders.app_data.join("Team Cherry").join("Hollow"),
        fx.folders.local_app_data.join("Hollow").join("Saved"),
        fx.folders
            .user_profile
            .join("AppData")
            .join("LocalLow")
            .join("Team Cherry")
            .join("Hollow"),
        fx.documents().join("My Games").join("Hollow"),
        fx.folders.user_profile.join("Saved Games").join("Hollow"),
        fx.root.join("Games").join("Hollow").join("saves"),
    ] {
        assert_eq!(refuse_path(&p, &fx.rules), None, "{}", p.display());
    }
}

#[test]
fn refuses_the_broad_folders_themselves_and_anything_above_them() {
    let fx = setup();
    let mut paths = vec![
        fx.folders.user_profile.clone(),
        fx.folders.user_profile.join("AppData"),
        fx.folders.app_data.clone(),
        fx.folders.local_app_data.clone(),
        fx.folders.user_profile.join("AppData").join("LocalLow"),
        fx.documents().to_path_buf(),
        fx.documents().join("My Games"),
        fx.folders.user_profile.join("Saved Games"),
        fx.root.join("Users"),
    ];
    // A drive letter path is a whole path only on Windows.
    if cfg!(windows) {
        paths.insert(0, PathBuf::from("C:\\"));
    }
    for p in paths {
        let why = refused(&p, &fx.rules);
        assert!(why.contains("too broad"), "{}: {why}", p.display());
    }
}

#[test]
fn refuses_a_relative_path_the_games_own_folder_playouts_folders_and_another_games() {
    let fx = setup();
    let (root, rules) = (&fx.root, &fx.rules);
    assert!(refused("saves", rules).contains("whole folder path"));
    assert!(refused(root.join("Games").join("Hollow"), rules).contains("too broad"));
    assert!(refused(root.join("Games"), rules).contains("too broad"));
    let in_bin = SaveFolderRules {
        exe_path: Some(
            root.join("Games")
                .join("Hollow")
                .join("bin")
                .join("Hollow.exe"),
        ),
        ..rules.clone()
    };
    assert!(
        refused(root.join("Games").join("Hollow").join("bin"), &in_bin).contains("holds the game")
    );
    assert!(refused(root.join("Emulation").join("saves"), rules).contains("PlayOut’s own"));
    assert!(refused(root.join("PlayOutData").join("x"), rules).contains("PlayOut’s own"));
    assert!(refused(root.join("PlayOut"), rules).contains("PlayOut’s own"));
    assert!(refused(
        fx.folders
            .app_data
            .join("Other")
            .join("saves")
            .join("slot1"),
        rules
    )
    .contains("Other Game"));
    assert!(refused(fx.folders.app_data.join("Other"), rules).contains("Other Game"));
}

// --- checkSaveFolder ----------------------------------------------------------------------------------------------

#[tokio::test]
async fn measures_a_real_folder() {
    let fx = setup();
    let dir = fx.folders.app_data.join("Hollow");
    mkdirp(&dir.join("slot"));
    write(&dir.join("user1.dat"), "abc");
    write(&dir.join("slot").join("user2.dat"), "defg");
    let m = check_save_folder(&dir, &fx.rules)
        .await
        .expect("the folder is accepted");
    assert_eq!(m.files.len(), 2);
    assert_eq!(m.bytes, 7);
}

#[tokio::test]
async fn refuses_a_missing_folder_a_file_a_junction_and_a_folder_holding_programs() {
    let fx = setup();
    let dir = fx.folders.app_data.join("Hollow");
    assert!(check_error(&dir, &fx.rules)
        .await
        .contains("is not a folder"));
    mkdirp(&fx.folders.app_data);
    write(&dir, "x");
    assert!(check_error(&dir, &fx.rules)
        .await
        .contains("is not a folder"));
    std::fs::remove_file(&dir).expect("the file is removed");
    let target = fx.root.join("elsewhere");
    mkdirp(&target);
    junction(&target, &dir);
    assert!(check_error(&dir, &fx.rules)
        .await
        .contains("link or junction"));
    // A folder reached through a junction above it.
    mkdirp(&target.join("saves"));
    assert!(check_error(&dir.join("saves"), &fx.rules)
        .await
        .contains("link or junction"));
    let progs = fx.folders.app_data.join("Progs");
    mkdirp(&progs);
    write(&progs.join("save.dat"), "x");
    write(&progs.join("steam_api64.dll"), "x");
    assert!(check_error(&progs, &fx.rules)
        .await
        .contains("holds programs"));
}

#[tokio::test]
async fn refuses_a_folder_over_512_mb() {
    let fx = setup();
    let dir = fx.folders.app_data.join("Big");
    mkdirp(&dir);
    sparse_file(&dir.join("world.dat"), 513);
    let why = check_error(&dir, &fx.rules).await;
    assert!(why.contains("513 MB, more than the 512 MB"), "{why}");
}

// --- refusePath: aliases and personal folders ---------------------------------------------------------------------

#[test]
fn refuses_network_device_and_stream_paths_aliases_the_rules_cannot_see_through() {
    let fx = setup();
    let saved_games = fx.folders.user_profile.join("Saved Games");
    let hollow = fx.folders.app_data.join("Hollow");
    for p in [
        format!("\\\\?\\{}", saved_games.display()),
        format!("\\\\.\\{}", hollow.display()),
        "\\\\localhost\\C$\\Users\\me\\Documents\\My Games\\Hollow".to_string(),
        "\\\\server\\share\\saves".to_string(),
        "//server/share/saves".to_string(),
        format!("{}::$INDEX_ALLOCATION", saved_games.display()),
        format!("{}:stream", hollow.display()),
    ] {
        let why = refused(&p, &fx.rules);
        assert!(why.contains("plain folder"), "{p}: {why}");
    }
}

#[test]
fn refuses_desktop_downloads_pictures_videos_music_onedrive_other_profiles_and_folders_below_a_drive_root(
) {
    let fx = setup();
    let mut paths: Vec<PathBuf> = [
        "Desktop",
        "Downloads",
        "Pictures",
        "Videos",
        "Music",
        "OneDrive",
    ]
    .iter()
    .map(|n| fx.folders.user_profile.join(n))
    .collect();
    paths.push(fx.root.join("Users").join("someone-else"));
    // Drive letter paths are whole paths only on Windows.
    if cfg!(windows) {
        paths.push(PathBuf::from("D:\\Stuff"));
        paths.push(PathBuf::from("E:\\"));
    }
    for p in paths {
        let why = refused(&p, &fx.rules);
        assert!(why.contains("too broad"), "{}: {why}", p.display());
    }
    // A game's own folder inside them is fine.
    assert_eq!(
        refuse_path(
            fx.folders
                .user_profile
                .join("Desktop")
                .join("Hollow")
                .join("saves"),
            &fx.rules
        ),
        None
    );
    assert_eq!(
        refuse_path(
            fx.folders
                .user_profile
                .join("OneDrive")
                .join("Hollow Saves"),
            &fx.rules
        ),
        None
    );
}

// --- checkSaveFolder: links inside --------------------------------------------------------------------------------

#[tokio::test]
async fn refuses_a_folder_holding_a_junction_naming_it() {
    let fx = setup();
    let dir = fx.folders.app_data.join("Hollow");
    mkdirp(&dir.join("slots"));
    write(&dir.join("user1.dat"), "abc");
    let target = fx.root.join("OtherDrive").join("profile1");
    mkdirp(&target);
    junction(&target, &dir.join("slots").join("profile1"));
    let why = check_error(&dir, &fx.rules).await;
    assert!(
        why.contains("link or junction (slots\\profile1)")
            || why.contains("link or junction (slots/profile1)"),
        "{why}"
    );
}
