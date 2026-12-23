//! Port of `src/main/recomp/install.test.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::anyhow;
use chrono::{TimeZone, Utc};
use futures::future::FutureExt;
use indexmap::IndexMap;
use playout_shared::recomp::{
    GameFileSource, InstalledRecomp, InstalledRecompVerified, RecompEntry, RecompGameFileChoice,
    RecompHost, RecompProgress, RecompProgressPhase, RecompSaveSource, RecompSource,
};
use sha2::{Digest, Sha256};

use super::assets::ReleaseAsset;
use super::install::{
    backup_player_files, dir_size, find_exe, format_bytes, install_recomp, not_game_reason,
    player_files, safe_recomp_folder, safe_recomp_id, uninstall_recomp, unscanned_warning,
    unverified_warning, write_zip, FreeSpaceFn, InstallDeps, RecompFolderRef, UninstallDeps,
    WriteZipEntry,
};
use super::releases::GhRelease;
use super::state::default_cloud_state;
use crate::emulator_setup::archive::SevenZipFn;
use crate::emulator_setup::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use crate::emulator_setup::types::{Runner, RunnerOptions};
use crate::logger::Logger;
use crate::util::zip::{extract_zip, list_zip, ZipOptions};

type Served = Arc<Mutex<HashMap<String, Vec<u8>>>>;

/// What `beforeEach` made: a temp folder with the Recompilations folder and the cache in it, the files the fake
/// host serves, and the progress reported.
struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    cache_dir: PathBuf,
    served: Served,
    progress: Arc<Mutex<Vec<RecompProgress>>>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("recomp-install-")
            .tempdir()
            .unwrap();
        let root = tmp.path().join("Recompilations");
        let cache_dir = tmp.path().join("cache");
        Fixture {
            tmp,
            root,
            cache_dir,
            served: Arc::new(Mutex::new(HashMap::new())),
            progress: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn tmp(&self) -> &Path {
        self.tmp.path()
    }

    fn progress(&self) -> Vec<RecompProgress> {
        self.progress.lock().unwrap().clone()
    }

    fn clear_progress(&self) {
        self.progress.lock().unwrap().clear();
    }

    fn served(&self, url: &str) -> Vec<u8> {
        self.served.lock().unwrap().get(url).cloned().unwrap()
    }

    fn deps(&self) -> InstallDeps {
        let served = self.served.clone();
        let fetch: Fetch = Arc::new(move |request: FetchRequest| {
            let data = served.lock().unwrap().get(&request.url).cloned();
            async move {
                Ok(match data {
                    None => FetchResponse::from_bytes(404, "missing"),
                    Some(data) => {
                        let length = data.len().to_string();
                        FetchResponse::from_bytes(200, data).with_header("content-length", &length)
                    }
                })
            }
            .boxed()
        });
        let seven_zip: SevenZipFn =
            Arc::new(|| async { Err(anyhow!("7-Zip is not available in tests")) }.boxed());
        let run: Runner = Arc::new(|_: &str, _: &[String], _: Option<RunnerOptions>| {
            async { Err(anyhow!("nothing is run in tests")) }.boxed()
        });
        let progress = self.progress.clone();
        InstallDeps {
            root: self.root.clone(),
            cache_dir: self.cache_dir.clone(),
            http: HttpDeps {
                fetch: Some(fetch),
                signal: None,
                log: Logger::silent(),
                retry_delay_ms: Some(0),
            },
            seven_zip,
            run,
            log: Logger::silent(),
            on_progress: Arc::new(move |p: RecompProgress| progress.lock().unwrap().push(p)),
            now: None,
            free_space: Some(free(1_000_000_000_000)),
            cleanup_timeout_ms: None,
        }
    }

    fn deps_at(&self, root: PathBuf) -> InstallDeps {
        InstallDeps {
            root,
            ..self.deps()
        }
    }

    fn uninstall_deps(&self) -> UninstallDeps {
        UninstallDeps {
            root: self.root.clone(),
            cache_dir: self.cache_dir.clone(),
            log: Logger::silent(),
            now: None,
            cleanup_timeout_ms: None,
        }
    }
}

fn free(bytes: u64) -> FreeSpaceFn {
    Arc::new(move |_: &Path| async move { Some(bytes) }.boxed())
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn entry() -> RecompEntry {
    RecompEntry {
        id: "github:zelda64recomp/zelda64recomp".to_string(),
        name: "Zelda 64: Recompiled".to_string(),
        game: "The Legend of Zelda: Majora's Mask".to_string(),
        system_id: "n64".to_string(),
        console: "Nintendo 64".to_string(),
        other_names: None,
        host: RecompHost::Github,
        repo: "Zelda64Recomp/Zelda64Recomp".to_string(),
        repo_url: "https://github.com/Zelda64Recomp/Zelda64Recomp".to_string(),
        author: "Zelda64Recomp".to_string(),
        blurb: String::new(),
        description: String::new(),
        features: vec![],
        tags: vec![],
        latest_tag: None,
        released: None,
        added_at: None,
        updated_at: None,
        download_bytes: None,
        stars: None,
        downloads: None,
        license: None,
        completeness: None,
        recommended: false,
        asset_pattern: None,
        exe: None,
        installer: false,
        scanned_sha256: None,
        scanned_asset: None,
        needs: vec![],
        setup_notes: vec![],
        save_paths: vec![],
        icon_url: None,
        cover_url: None,
        hero_url: None,
        archived: false,
        sources: vec![RecompSource::DecompBuddy],
        rl: None,
    }
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// `Math.random().toString(36).slice(2)`: a suffix no other call gives.
fn unique() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    format!("{:06}", NEXT.fetch_add(1, Ordering::Relaxed))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DigestKind {
    Good,
    Bad,
    None,
}

#[derive(Clone, Copy)]
struct AssetOpts {
    digest: DigestKind,
    tag: &'static str,
}

impl Default for AssetOpts {
    fn default() -> Self {
        AssetOpts {
            digest: DigestKind::Good,
            tag: "v1",
        }
    }
}

/// A zip of `files` (path -> text) made with PlayOut's writer, served at a GitHub download URL.
async fn zip_asset(
    fx: &Fixture,
    name: &str,
    files: &[(&str, &str)],
    opts: AssetOpts,
) -> ReleaseAsset {
    let src = fx.tmp().join(format!("src-{name}-{}", unique()));
    let mut entries: Vec<WriteZipEntry> = Vec::new();
    for (rel, text) in files {
        let mut path = src.clone();
        for part in rel.split('/') {
            path.push(part);
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        entries.push(WriteZipEntry {
            name: rel.to_string(),
            path,
        });
    }
    let zip_path = fx.tmp().join(format!("{name}-{}.zip", unique()));
    write_zip(&zip_path, &entries).await.unwrap();
    raw_asset(fx, name, std::fs::read(&zip_path).unwrap(), opts)
}

fn raw_asset(fx: &Fixture, name: &str, data: Vec<u8>, opts: AssetOpts) -> ReleaseAsset {
    let url = format!(
        "https://github.com/Zelda64Recomp/Zelda64Recomp/releases/download/{}/{name}",
        opts.tag
    );
    let digest = match opts.digest {
        DigestKind::None => None,
        DigestKind::Bad => Some(format!("sha256:{}", "0".repeat(64))),
        DigestKind::Good => Some(format!("sha256:{}", sha(&data))),
    };
    let size = data.len() as u64;
    fx.served.lock().unwrap().insert(url.clone(), data);
    ReleaseAsset {
        name: name.to_string(),
        size,
        browser_download_url: url,
        digest,
    }
}

fn release(tag: &str, assets: Vec<ReleaseAsset>) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: None,
        prerelease: false,
        draft: false,
        body: None,
        html_url: String::new(),
        assets,
    }
}

const V1_FILES: &[(&str, &str)] = &[
    ("Zelda64Recompiled/Zelda64Recompiled.exe", "program v1"),
    ("Zelda64Recompiled/crashpad_handler.exe", "crash handler"),
    ("Zelda64Recompiled/assets/keep.dat", "same in both"),
    ("Zelda64Recompiled/assets/old.dat", "dropped in v2"),
    (
        "Zelda64Recompiled/assets/oldchanged.dat",
        "dropped in v2 but the player changed it",
    ),
    (
        "Zelda64Recompiled/olddir/x.txt",
        "a folder v2 no longer has",
    ),
];

fn read_text(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn readdir(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn phases(progress: &[RecompProgress]) -> Vec<RecompProgressPhase> {
    progress.iter().map(|p| p.phase).collect()
}

// --- installRecomp ---

#[tokio::test]
async fn install_recomp_installs_a_zip_single_top_folder_removed_checked_against_github_digest_program_found(
) {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Zelda64Recompiled-v1.2.2-Windows.zip",
        V1_FILES,
        AssetOpts::default(),
    )
    .await;
    let rec = install_recomp(
        &entry(),
        &release("v1.2.2", vec![asset.clone()]),
        None,
        &fx.deps(),
    )
    .await
    .unwrap();
    let dir = fx
        .root
        .join("Zelda 64 Recompiled (zelda64recomp-zelda64recomp)");
    assert_eq!(rec.dir, s(&dir));
    assert_eq!(read_text(dir.join("Zelda64Recompiled.exe")), "program v1");
    assert_eq!(rec.id, "github:zelda64recomp/zelda64recomp");
    assert_eq!(rec.tag, "v1.2.2");
    assert_eq!(rec.asset, "Zelda64Recompiled-v1.2.2-Windows.zip");
    assert_eq!(rec.verified, InstalledRecompVerified::Github);
    assert_eq!(rec.sha256, sha(&fx.served(&asset.browser_download_url)));
    assert_eq!(rec.exe.as_deref(), Some("Zelda64Recompiled.exe"));
    assert_eq!(rec.download_bytes, asset.size);
    assert_eq!(rec.prev_tag, None);
    assert!(!rec.auto_update);
    assert!(rec.save_paths.is_empty());
    assert_eq!(rec.save_source, None);
    assert_eq!(
        rec.release_files,
        strings(&[
            "assets/keep.dat",
            "assets/old.dat",
            "assets/oldchanged.dat",
            "crashpad_handler.exe",
            "olddir/x.txt",
            "zelda64recompiled.exe",
        ])
    );
    assert_eq!(rec.disk_bytes, Some(dir_size(&dir).await));
    assert!(rec.disk_bytes.unwrap() > 0);
    assert!(!PathBuf::from(format!("{}.staging", s(&dir))).exists());
    assert!(!fx
        .cache_dir
        .join("downloads")
        .join("zelda64recomp-zelda64recomp")
        .exists());
    let progress = fx.progress();
    let phases = phases(&progress);
    assert_eq!(phases[0], RecompProgressPhase::Checking);
    assert!(phases.contains(&RecompProgressPhase::Downloading));
    assert!(phases.contains(&RecompProgressPhase::Extracting));
    assert_eq!(phases.last(), Some(&RecompProgressPhase::Done));
    assert!(progress.iter().all(|p| p.warning.is_none()));
}

#[tokio::test]
async fn install_recomp_installs_a_download_without_a_checksum_with_a_warning() {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts {
            digest: DigestKind::None,
            ..Default::default()
        },
    )
    .await;
    let rec = install_recomp(
        &entry(),
        &release("v1", vec![asset.clone()]),
        None,
        &fx.deps(),
    )
    .await
    .unwrap();
    assert_eq!(rec.verified, InstalledRecompVerified::Unverified);
    assert_eq!(rec.sha256, sha(&fx.served(&asset.browser_download_url)));
    let last = fx.progress().pop().unwrap();
    assert_eq!(last.phase, RecompProgressPhase::Done);
    assert_eq!(last.warning, Some(unverified_warning()));
}

#[tokio::test]
async fn install_recomp_warns_for_a_recompilation_someone_added_never_scanned_even_with_githubs_checksum(
) {
    let fx = Fixture::new();
    for sources in [
        vec![RecompSource::User],
        vec![RecompSource::Playout],
        vec![RecompSource::Playout, RecompSource::User],
    ] {
        fx.clear_progress();
        let asset = zip_asset(
            &fx,
            "Game-windows.zip",
            &[("Game.exe", "x")],
            AssetOpts::default(),
        )
        .await;
        let added = RecompEntry {
            sources: sources.clone(),
            ..entry()
        };
        let rec = install_recomp(&added, &release("v1", vec![asset]), None, &fx.deps())
            .await
            .unwrap();
        assert_eq!(rec.verified, InstalledRecompVerified::Github, "{sources:?}");
        let last = fx.progress().pop().unwrap();
        assert_eq!(last.phase, RecompProgressPhase::Done, "{sources:?}");
        assert_eq!(last.warning, Some(unscanned_warning()), "{sources:?}");
        std::fs::remove_dir_all(&rec.dir).unwrap();
    }
    // A catalog's entry with the same checksum: no warning.
    fx.clear_progress();
    let asset = zip_asset(
        &fx,
        "Game-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts::default(),
    )
    .await;
    let listed = RecompEntry {
        sources: vec![RecompSource::DecompBuddy, RecompSource::Playout],
        ..entry()
    };
    install_recomp(&listed, &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap();
    assert!(fx.progress().iter().all(|p| p.warning.is_none()));
}

#[tokio::test]
async fn install_recomp_fails_on_a_checksum_mismatch_and_installs_nothing() {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts {
            digest: DigestKind::Bad,
            ..Default::default()
        },
    )
    .await;
    let err = install_recomp(&entry(), &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("checksum"), "{err}");
    assert!(!fx.root.join(safe_recomp_folder(&entry())).exists());
    assert_eq!(
        fx.progress().last().map(|p| p.phase),
        Some(RecompProgressPhase::Failed)
    );
}

#[tokio::test]
async fn install_recomp_prefers_decomp_buddys_scanned_checksum_for_exactly_its_release_and_file() {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-v1-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts {
            digest: DigestKind::None,
            ..Default::default()
        },
    )
    .await;
    let good = sha(&fx.served(&asset.browser_download_url));
    let scanned_entry = RecompEntry {
        latest_tag: Some("v1".to_string()),
        asset_pattern: Some("Game-v1-windows.zip".to_string()),
        scanned_sha256: Some(good.to_uppercase()),
        ..entry()
    };
    let rec = install_recomp(
        &scanned_entry,
        &release("v1", vec![asset.clone()]),
        None,
        &fx.deps(),
    )
    .await
    .unwrap();
    assert_eq!(rec.verified, InstalledRecompVerified::Scanned);

    let wrong = RecompEntry {
        latest_tag: Some("v1".to_string()),
        asset_pattern: Some("Game-v1-windows.zip".to_string()),
        scanned_sha256: Some("f".repeat(64)),
        ..entry()
    };
    let err = install_recomp(
        &wrong,
        &release("v1", vec![asset.clone()]),
        None,
        &fx.deps_at(fx.tmp().join("other")),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("checksum"), "{err}");
    // Another release: the scanned checksum does not apply.
    let other = install_recomp(
        &wrong,
        &release("v2", vec![asset]),
        None,
        &fx.deps_at(fx.tmp().join("third")),
    )
    .await
    .unwrap();
    assert_eq!(other.verified, InstalledRecompVerified::Unverified);
}

#[tokio::test]
async fn install_recomp_uses_the_scanned_checksum_for_the_file_the_catalog_names_also_behind_a_wildcard_pattern(
) {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-v1-Windows.zip",
        &[("Game.exe", "x")],
        AssetOpts {
            digest: DigestKind::None,
            ..Default::default()
        },
    )
    .await;
    let good = sha(&fx.served(&asset.browser_download_url));
    let wild = RecompEntry {
        latest_tag: Some("v1".to_string()),
        asset_pattern: Some("Game-*-Windows.zip".to_string()),
        scanned_sha256: Some(good),
        scanned_asset: Some("game-v1-windows.zip".to_string()),
        ..entry()
    };
    let rec = install_recomp(&wild, &release("v1", vec![asset.clone()]), None, &fx.deps())
        .await
        .unwrap();
    assert_eq!(rec.verified, InstalledRecompVerified::Scanned);

    let wrong = RecompEntry {
        latest_tag: Some("v1".to_string()),
        asset_pattern: Some("Game-*-Windows.zip".to_string()),
        scanned_sha256: Some("f".repeat(64)),
        scanned_asset: Some("Game-v1-Windows.zip".to_string()),
        ..entry()
    };
    let err = install_recomp(
        &wrong,
        &release("v1", vec![asset.clone()]),
        None,
        &fx.deps_at(fx.tmp().join("other")),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("checksum"), "{err}");
    // An older catalog without the file name: a wildcard pattern names no file, the checksum is not applied.
    let old = RecompEntry {
        latest_tag: Some("v1".to_string()),
        asset_pattern: Some("Game-*-Windows.zip".to_string()),
        scanned_sha256: Some("f".repeat(64)),
        ..entry()
    };
    let unverified = install_recomp(
        &old,
        &release("v1", vec![asset]),
        None,
        &fx.deps_at(fx.tmp().join("third")),
    )
    .await
    .unwrap();
    assert_eq!(unverified.verified, InstalledRecompVerified::Unverified);
}

async fn install_v1(fx: &Fixture) -> InstalledRecomp {
    let asset = zip_asset(
        fx,
        "Zelda64Recompiled-v1-Windows.zip",
        V1_FILES,
        AssetOpts::default(),
    )
    .await;
    install_recomp(&entry(), &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap()
}

const V2: AssetOpts = AssetOpts {
    digest: DigestKind::Good,
    tag: "v2",
};

#[tokio::test]
async fn install_recomp_stops_an_update_changing_nothing_when_the_player_files_cannot_be_backed_up()
{
    let fx = Fixture::new();
    let v1 = install_v1(&fx).await;
    let dir = PathBuf::from(&v1.dir);
    std::fs::write(dir.join("config.ini"), "fullscreen=1").unwrap();
    // A file where the backups folder should be: the backup cannot be written.
    std::fs::create_dir_all(fx.root.join(".playout")).unwrap();
    std::fs::write(fx.root.join(".playout").join("backups"), "in the way").unwrap();
    let v2_asset = zip_asset(
        &fx,
        "Zelda64Recompiled-v2-Windows.zip",
        &[
            ("Zelda64Recompiled/Zelda64Recompiled.exe", "program v2"),
            ("Zelda64Recompiled/config.ini", "fullscreen=0"),
        ],
        V2,
    )
    .await;
    let err = install_recomp(
        &entry(),
        &release("v2", vec![v2_asset]),
        Some(&v1),
        &fx.deps(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("could not be backed up"), "{err}");
    assert_eq!(read_text(dir.join("config.ini")), "fullscreen=1");
    assert_eq!(read_text(dir.join("Zelda64Recompiled.exe")), "program v1");
    assert!(!PathBuf::from(format!("{}.staging", s(&dir))).exists());
}

#[tokio::test]
async fn install_recomp_keeps_a_player_file_the_backup_leaves_out_when_the_new_release_ships_one_of_that_name(
) {
    let fx = Fixture::new();
    let v1 = install_v1(&fx).await;
    let dir = PathBuf::from(&v1.dir);
    std::fs::write(dir.join("mm.z64"), "my rom").unwrap(); // game data: never in the backup zip
    std::fs::write(dir.join("config.ini"), "mine").unwrap(); // in the backup zip: replaced
    let v2_asset = zip_asset(
        &fx,
        "Zelda64Recompiled-v2-Windows.zip",
        &[
            ("Zelda64Recompiled/Zelda64Recompiled.exe", "program v2"),
            ("Zelda64Recompiled/mm.z64", "shipped"),
            ("Zelda64Recompiled/config.ini", "default"),
        ],
        V2,
    )
    .await;
    install_recomp(
        &entry(),
        &release("v2", vec![v2_asset]),
        Some(&v1),
        &fx.deps(),
    )
    .await
    .unwrap();
    assert_eq!(read_text(dir.join("mm.z64")), "shipped");
    assert_eq!(read_text(dir.join("mm.z64.playout-old")), "my rom");
    assert_eq!(read_text(dir.join("config.ini")), "default");
    assert!(!dir.join("config.ini.playout-old").exists());
}

#[tokio::test]
async fn install_recomp_updates_over_the_old_release_keeping_the_player_files_and_backing_them_up()
{
    let fx = Fixture::new();
    let v1 = install_v1(&fx).await;
    let game_files: IndexMap<String, RecompGameFileChoice> = IndexMap::from([(
        "game".to_string(),
        RecompGameFileChoice {
            path: "C:\\roms\\mm.z64".to_string(),
            source: GameFileSource::Picked,
        },
    )]);
    let previous = InstalledRecomp {
        auto_update: true,
        save_paths: strings(&["{install}/saves"]),
        save_source: Some(RecompSaveSource::Detected),
        game_files: game_files.clone(),
        ..v1.clone()
    };
    let dir = PathBuf::from(&v1.dir);
    // The player's own files.
    std::fs::create_dir_all(dir.join("saves")).unwrap();
    std::fs::write(dir.join("saves").join("slot1.sav"), "my save").unwrap();
    std::fs::write(dir.join("config.ini"), "fullscreen=1").unwrap();
    std::fs::write(dir.join("mm.z64"), "a rom (game data: not backed up)").unwrap();
    std::fs::create_dir(dir.join("cache")).unwrap();
    std::fs::write(dir.join("cache").join("shader.bin"), "cache").unwrap();
    let later = SystemTime::now() + Duration::from_millis(60_000);
    let changed = dir.join("assets").join("oldchanged.dat");
    std::fs::write(&changed, "changed by the player").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&changed)
        .unwrap()
        .set_modified(later)
        .unwrap();

    let v2_asset = zip_asset(
        &fx,
        "Zelda64Recompiled-v2-Windows.zip",
        &[
            ("Zelda64Recompiled/Zelda64Recompiled.exe", "program v2"),
            ("Zelda64Recompiled/assets/keep.dat", "same in both"),
            ("Zelda64Recompiled/assets/new.dat", "new in v2"),
        ],
        V2,
    )
    .await;
    let rec = install_recomp(
        &entry(),
        &release("v2", vec![v2_asset]),
        Some(&previous),
        &fx.deps(),
    )
    .await
    .unwrap();

    assert_eq!(rec.dir, s(&dir));
    assert_eq!(read_text(dir.join("Zelda64Recompiled.exe")), "program v2");
    assert_eq!(read_text(dir.join("assets").join("new.dat")), "new in v2");
    assert_eq!(read_text(dir.join("saves").join("slot1.sav")), "my save");
    assert_eq!(read_text(dir.join("config.ini")), "fullscreen=1");
    assert_eq!(read_text(&changed), "changed by the player");
    assert!(!dir.join("assets").join("old.dat").exists());
    assert!(!dir.join("crashpad_handler.exe").exists());
    assert!(!dir.join("olddir").exists());
    assert!(!PathBuf::from(format!("{}.staging", s(&dir))).exists());

    assert_eq!(rec.tag, "v2");
    assert_eq!(rec.prev_tag.as_deref(), Some("v1"));
    assert_eq!(rec.installed_at, v1.installed_at);
    assert!(rec.auto_update);
    assert_eq!(rec.save_paths, strings(&["{install}/saves"]));
    assert_eq!(rec.save_source, Some(RecompSaveSource::Detected));
    assert_eq!(rec.game_files, game_files);
    assert_eq!(rec.exe.as_deref(), Some("Zelda64Recompiled.exe"));
    assert_eq!(
        rec.release_files,
        strings(&["assets/keep.dat", "assets/new.dat", "zelda64recompiled.exe"])
    );

    let backups = fx
        .root
        .join(".playout")
        .join("backups")
        .join("zelda64recomp-zelda64recomp");
    let zips = readdir(&backups);
    assert_eq!(zips.len(), 1);
    let mut names: Vec<String> = list_zip(backups.join(&zips[0]))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        strings(&["assets/oldchanged.dat", "config.ini", "saves/slot1.sav"])
    );
}

#[tokio::test]
async fn install_recomp_saves_an_installer_for_the_player_to_run_never_running_it() {
    let fx = Fixture::new();
    let mut data = b"MZ".to_vec();
    data.extend(vec![1u8; 100]);
    let asset = raw_asset(
        &fx,
        "Game-1.0-Setup.exe",
        data.clone(),
        AssetOpts::default(),
    );
    let rec = install_recomp(&entry(), &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap();
    assert_eq!(rec.exe.as_deref(), Some("Game-1.0-Setup.exe"));
    assert_eq!(rec.release_files, strings(&["game-1.0-setup.exe"]));
    assert_eq!(
        std::fs::read(Path::new(&rec.dir).join("Game-1.0-Setup.exe"))
            .unwrap()
            .len(),
        data.len()
    );
}

#[tokio::test]
async fn install_recomp_places_a_portable_program_as_it_is() {
    let fx = Fixture::new();
    let mut data = b"MZ".to_vec();
    data.extend(vec![7u8; 200]);
    let asset = raw_asset(&fx, "SomeGame-windows.exe", data, AssetOpts::default());
    let rec = install_recomp(&entry(), &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap();
    assert_eq!(rec.exe.as_deref(), Some("SomeGame-windows.exe"));
    assert_eq!(rec.release_files, strings(&["somegame-windows.exe"]));
}

#[tokio::test]
async fn install_recomp_refuses_without_three_times_the_download_free() {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts::default(),
    )
    .await;
    let deps = InstallDeps {
        free_space: Some(free(asset.size * 2)),
        ..fx.deps()
    };
    let err = install_recomp(&entry(), &release("v1", vec![asset]), None, &deps)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Not enough free space"), "{err}");
}

#[tokio::test]
async fn install_recomp_refuses_a_release_without_a_windows_build_and_a_file_from_another_site() {
    let fx = Fixture::new();
    let linux = zip_asset(
        &fx,
        "Game-linux.zip",
        &[("game", "x")],
        AssetOpts::default(),
    )
    .await;
    let err = install_recomp(&entry(), &release("v1", vec![linux]), None, &fx.deps())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no download for Windows"), "{err}");
    let elsewhere = ReleaseAsset {
        browser_download_url: "https://evil.example/Game-windows.zip".to_string(),
        ..zip_asset(
            &fx,
            "Game-windows.zip",
            &[("Game.exe", "x")],
            AssetOpts::default(),
        )
        .await
    };
    let err = install_recomp(&entry(), &release("v1", vec![elsewhere]), None, &fx.deps())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("own site"), "{err}");
}

// --- uninstallRecomp ---

#[tokio::test]
async fn uninstall_recomp_backs_up_the_player_files_and_removes_the_folder() {
    let fx = Fixture::new();
    let asset = zip_asset(
        &fx,
        "Game-windows.zip",
        &[("Game.exe", "x")],
        AssetOpts::default(),
    )
    .await;
    let rec = install_recomp(&entry(), &release("v1", vec![asset]), None, &fx.deps())
        .await
        .unwrap();
    std::fs::write(Path::new(&rec.dir).join("save.dat"), "progress").unwrap();
    uninstall_recomp(&rec, fx.uninstall_deps()).await.unwrap();
    assert!(!Path::new(&rec.dir).exists());
    let backups = readdir(
        fx.root
            .join(".playout")
            .join("backups")
            .join(safe_recomp_id(&rec.id)),
    );
    assert_eq!(backups.len(), 1);
}

#[tokio::test]
async fn player_files_takes_the_save_folders_before_other_files_fill_the_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let sized = |rel: String, size: u64| {
        let file = tmp.path().join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::File::create(file).unwrap().set_len(size).unwrap();
    };
    // More than a backup holds, all of it before "userdata" by name.
    for i in 0..40 {
        sized(format!("game/{i:02}.dat"), 16 * 1024 * 1024);
    }
    sized("userdata/B13/Slot1.sav/Profile.dat".to_string(), 100);
    let files = player_files(tmp.path(), &[], None).await;
    let keys: Vec<&str> = files.iter().map(|f| f.key.as_str()).collect();
    assert_eq!(keys.len(), 32);
    assert_eq!(keys[0], "game/00.dat");
    assert_eq!(keys[31], "userdata/b13/slot1.sav/profile.dat");
}

/// A record of which only the id, the folder and the (empty) release files matter.
fn installed_at(id: &str, dir: &Path) -> InstalledRecomp {
    InstalledRecomp {
        id: id.to_string(),
        dir: s(dir),
        tag: String::new(),
        published_at: None,
        asset: String::new(),
        download_bytes: 0,
        disk_bytes: None,
        sha256: String::new(),
        verified: InstalledRecompVerified::Unverified,
        exe: None,
        exe_chosen: None,
        auto_exe: None,
        exe_identified: None,
        image_ask_after: None,
        installed_at: String::new(),
        updated_at: String::new(),
        release_files: vec![],
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: vec![],
        save_source: None,
        save_suggestions: None,
        save_copy_folder: None,
        old_copy_adopted: None,
        cloud: default_cloud_state(),
        prev_tag: None,
        pinned_tag: None,
        imported: None,
    }
}

#[tokio::test]
async fn uninstall_recomp_never_deletes_a_folder_outside_the_recompilations_folder() {
    let fx = Fixture::new();
    let outside = fx.tmp().join("elsewhere");
    std::fs::create_dir(&outside).unwrap();
    let rec = installed_at("github:a/b", &outside);
    let err = uninstall_recomp(&rec, fx.uninstall_deps())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not inside"), "{err}");
    let at_root = installed_at("github:a/b", &fx.root);
    let err = uninstall_recomp(&at_root, fx.uninstall_deps())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not inside"), "{err}");
    assert!(outside.exists());
}

// --- findExe ---

fn layout(fx: &Fixture, files: &[&str]) -> PathBuf {
    let dir = fx.tmp().join(format!("exe-{}", unique()));
    for f in files {
        let mut path = dir.clone();
        for part in f.split('/') {
            path.push(part);
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
    }
    dir
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

#[tokio::test]
async fn find_exe_uses_the_hint_as_a_relative_path_or_a_bare_name_searched_below() {
    let fx = Fixture::new();
    let e = entry();
    let dir = layout(&fx, &["bin/x64/Game.exe", "Other.exe"]);
    let expected = Some(s(Path::new("bin").join("x64").join("Game.exe")));
    assert_eq!(find_exe(&dir, Some("bin/x64/Game.exe"), &e).await, expected);
    assert_eq!(find_exe(&dir, Some("game.EXE"), &e).await, expected);
}

#[tokio::test]
async fn find_exe_skips_uninstallers_crash_handlers_runtimes_and_setup_programs() {
    let fx = Fixture::new();
    let e = entry();
    let dir = layout(
        &fx,
        &[
            "unins000.exe",
            "crashpad_handler.exe",
            "vc_redist.x64.exe",
            "MyPort.exe",
        ],
    );
    assert_eq!(find_exe(&dir, None, &e).await, some("MyPort.exe"));
}

#[tokio::test]
async fn find_exe_picks_the_game_over_an_extractor_or_tool_in_a_subfolder() {
    let fx = Fixture::new();
    let e = entry();
    assert_eq!(
        find_exe(
            layout(&fx, &["soh.exe", "assets/extractor/ZAPD.exe"]),
            None,
            &e
        )
        .await,
        some("soh.exe")
    );
    assert_eq!(
        find_exe(
            layout(&fx, &["tools/wadgen.exe", "DOOM64EX-Plus.exe"]),
            None,
            &e
        )
        .await,
        some("DOOM64EX-Plus.exe")
    );
}

#[tokio::test]
async fn find_exe_of_several_programs_prefers_the_one_named_like_the_project() {
    let fx = Fixture::new();
    let e = entry();
    let dir = layout(
        &fx,
        &["RT64Tool.exe", "Zelda64Recompiled.exe", "tools/patcher.exe"],
    );
    assert_eq!(
        find_exe(&dir, None, &e).await,
        some("Zelda64Recompiled.exe")
    );
    assert_eq!(
        find_exe(&dir, Some("missing.exe"), &e).await,
        some("Zelda64Recompiled.exe")
    );
    assert_eq!(find_exe(layout(&fx, &["readme.txt"]), None, &e).await, None);
}

// --- notGameReason ---

#[test]
fn not_game_reason_names_runtime_installers_extractors_and_tools_also_by_their_folder() {
    for f in [
        "oalinst.exe",
        "windowsdesktop-runtime-8.0.0-win-x64.exe",
        "dotnet-runtime-6.0.0-win-x64.exe",
        "NDP472-KB4054530-x86-x64-AllOS-ENU.exe",
        "PhysX_9.21.0713_SystemSoftware.exe",
    ] {
        assert_eq!(not_game_reason(f), some("Runtime installer"), "{f}");
    }
    for f in [
        "assets/extractor/ZAPD.exe",
        "ZAPD.exe",
        "tools\\wadgen.exe",
        "RT64Tool.exe",
    ] {
        assert_eq!(not_game_reason(f), some("Helper program"), "{f}");
    }
    assert_eq!(
        not_game_reason("tools/Anything.exe"),
        some("Helper program")
    );
    assert_eq!(
        not_game_reason("redist/Something.exe"),
        some("Helper program")
    );
    for f in [
        "soh.exe",
        "2ship.exe",
        "DOOM64EX-Plus.exe",
        "bin/x64/Game.exe",
    ] {
        assert_eq!(not_game_reason(f), None, "{f}");
    }
}

// --- names, sizes and backups ---

#[test]
fn names_sizes_and_backups_makes_safe_unique_folder_names() {
    assert_eq!(
        safe_recomp_folder(&entry()),
        "Zelda 64 Recompiled (zelda64recomp-zelda64recomp)"
    );
    assert_eq!(
        safe_recomp_folder(RecompFolderRef {
            id: "gitlab:Group/Sub/Proj#mario-kart-64",
            name: "A/B: C?. ",
        }),
        "A B C (gitlab-group-sub-proj-mario-kart-64)"
    );
    assert_eq!(
        safe_recomp_id(&format!("github:{}", "x".repeat(200))).len(),
        79
    );
}

#[tokio::test]
async fn names_sizes_and_backups_sums_folder_sizes() {
    let fx = Fixture::new();
    let dir = fx.tmp().join("size");
    std::fs::create_dir_all(dir.join("a").join("b")).unwrap();
    std::fs::write(dir.join("one"), "12345").unwrap();
    std::fs::write(dir.join("a").join("b").join("two"), "123").unwrap();
    assert_eq!(dir_size(&dir).await, 8);
    assert_eq!(dir_size(fx.tmp().join("missing")).await, 0);
}

#[tokio::test]
async fn names_sizes_and_backups_writes_zips_playout_and_other_readers_can_open_and_keeps_the_newest_five_backups(
) {
    let fx = Fixture::new();
    let dir = fx.tmp().join("player");
    std::fs::create_dir_all(dir.join("saves")).unwrap();
    std::fs::write(dir.join("saves").join("a.sav"), "A".repeat(5000)).unwrap();
    std::fs::write(dir.join("game.exe"), "release file").unwrap();
    let backups = fx.tmp().join("backups");
    for i in 0..7 {
        backup_player_files(
            &dir,
            &strings(&["game.exe"]),
            &backups,
            Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, i).unwrap(),
            None,
        )
        .await
        .unwrap();
    }
    let zips = readdir(&backups);
    assert_eq!(zips.len(), 5);
    assert_eq!(zips[0], "2026-01-01T00-00-02.000Z.zip");
    let out = fx.tmp().join("out");
    extract_zip(backups.join(&zips[4]), &out, None, ZipOptions::default())
        .await
        .unwrap();
    assert_eq!(read_text(out.join("saves").join("a.sav")), "A".repeat(5000));
    assert!(!out.join("game.exe").exists());
    assert_eq!(
        backup_player_files(fx.tmp().join("missing"), &[], &backups, Utc::now(), None)
            .await
            .unwrap(),
        None
    );
}

/// Not in the TypeScript tests: the sizes of the "not enough free space" message read as JS wrote them (toFixed and
/// Math.round send a tie up).
#[test]
fn names_sizes_and_backups_formats_sizes_as_javascript_did() {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    assert_eq!(format_bytes(0), "1 KB");
    assert_eq!(format_bytes(KB * 5 / 2), "3 KB");
    assert_eq!(format_bytes(MB * 5 / 2), "3 MB");
    assert_eq!(format_bytes(GB - 1), "1024 MB");
    assert_eq!(format_bytes(GB), "1.0 GB");
    assert_eq!(format_bytes(GB * 5 / 4), "1.3 GB");
    assert_eq!(format_bytes(GB * 9 / 4), "2.3 GB");
    assert_eq!(format_bytes(GB * 7 / 4), "1.8 GB");
}
