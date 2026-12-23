//! Port of `src/main/recomp/install-asar.test.ts`: a recompilation whose release ships an Electron app (King Kong
//! Recompiled: launcher\easter-egg\resources\app.asar). Under Electron's asar-patched fs the install used to fail to
//! unpack the archive, and then hang for hours removing the staging folder; here the file system is the plain one,
//! and the tests keep what they checked: the archive is a file like any other, and a removal that cannot end fails
//! instead of hanging.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::anyhow;
use futures::future::FutureExt;
use playout_shared::recomp::{
    InstalledRecomp, RecompEntry, RecompHost, RecompProgress, RecompProgressPhase, RecompSource,
};
use sha2::{Digest, Sha256};

use super::assets::ReleaseAsset;
use super::install::{
    dir_size, find_exe, install_recomp, list_files, safe_recomp_folder, uninstall_recomp,
    write_zip, InstallDeps, ListFilesOptions, RemoveForTests, WriteZipEntry, REMOVE_FOR_TESTS,
};
use super::releases::GhRelease;
use crate::emulator_setup::archive::SevenZipFn;
use crate::emulator_setup::download::{Fetch, FetchRequest, FetchResponse, HttpDeps};
use crate::emulator_setup::types::{Runner, RunnerOptions};
use crate::logger::Logger;
use crate::util::asar_fixture::{not_an_asar, tiny_asar};
use crate::util::real_fs::{rm, with_timeout, RM_TREE};
use crate::util::zip::{extract_zip, ZipOptions};

const ASAR: &str = "launcher/easter-egg/resources/app.asar";

type Served = Arc<Mutex<HashMap<String, Vec<u8>>>>;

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
            .prefix("recomp-asar-")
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

    fn deps(&self, cleanup_timeout_ms: Option<u64>) -> InstallDeps {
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
            free_space: Some(Arc::new(|_: &Path| {
                async { Some(1_000_000_000_000u64) }.boxed()
            })),
            cleanup_timeout_ms,
        }
    }

    /// `afterEach`. Bounded: if the code under test left an archive open, the test fails instead of hanging here.
    async fn finish(self) {
        REMOVE_FOR_TESTS.with(|cell| *cell.borrow_mut() = None);
        let tmp = self.tmp.path().to_path_buf();
        let shown = s(&tmp);
        with_timeout(
            async { rm(&tmp, RM_TREE).await.map_err(anyhow::Error::from) },
            20_000,
            move || anyhow!("{shown} could not be removed: something kept a file open"),
        )
        .await
        .unwrap();
    }
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn entry() -> RecompEntry {
    RecompEntry {
        id: "github:tekrantgaming/king-kong-recompiled".to_string(),
        name: "King Kong Recompiled".to_string(),
        game: "Peter Jackson's King Kong".to_string(),
        system_id: "xbox360".to_string(),
        console: "Xbox 360".to_string(),
        other_names: None,
        host: RecompHost::Github,
        repo: "TekRantGaming/king-kong-recompiled".to_string(),
        repo_url: "https://github.com/TekRantGaming/king-kong-recompiled".to_string(),
        author: "TekRantGaming".to_string(),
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

type Files = Vec<(String, Vec<u8>)>;

fn total_bytes(files: &Files) -> u64 {
    files.iter().map(|(_, data)| data.len() as u64).sum()
}

/// A path under `base` from a '/'-separated relative one.
fn under(base: &Path, rel: &str) -> PathBuf {
    let mut path = base.to_path_buf();
    for part in rel.split('/') {
        path.push(part);
    }
    path
}

/// The release's layout: the game, an Electron easter egg with its app.asar, a nested zip, assets.
async fn king_kong_files(fx: &Fixture, asar: &[u8], version: &str) -> Files {
    let nested = fx.tmp().join(format!("nested-{version}"));
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("extra.txt"), format!("extra {version}")).unwrap();
    let nested_zip = fx.tmp().join(format!("update-extra-files-{version}.zip"));
    write_zip(
        &nested_zip,
        &[WriteZipEntry {
            name: "extra.txt".to_string(),
            path: nested.join("extra.txt"),
        }],
    )
    .await
    .unwrap();
    vec![
        (
            "KingKong/king_kong.exe".to_string(),
            format!("game {version}").into_bytes(),
        ),
        (
            "KingKong/launcher/easter-egg/LegallyDistinctGorilla.exe".to_string(),
            b"electron app".to_vec(),
        ),
        (
            "KingKong/launcher/easter-egg/ffmpeg.dll".to_string(),
            b"ffmpeg".to_vec(),
        ),
        (
            "KingKong/launcher/easter-egg/locales/en-US.pak".to_string(),
            b"pak".to_vec(),
        ),
        (format!("KingKong/{ASAR}"), asar.to_vec()),
        (
            "KingKong/update-extra-files.zip".to_string(),
            std::fs::read(&nested_zip).unwrap(),
        ),
        ("KingKong/glyphs/a.png".to_string(), b"png".to_vec()),
        (
            "KingKong/mods-builtin/cel-shading/mod.toml".to_string(),
            b"name = \"cel\"".to_vec(),
        ),
    ]
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

async fn zip_of(fx: &Fixture, name: &str, files: &Files) -> PathBuf {
    let src = fx.tmp().join(format!("src-{name}"));
    let mut entries: Vec<WriteZipEntry> = Vec::new();
    for (rel, data) in files {
        let path = under(&src, rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        entries.push(WriteZipEntry {
            name: rel.clone(),
            path,
        });
    }
    let zip = fx.tmp().join(name);
    write_zip(&zip, &entries).await.unwrap();
    zip
}

async fn release_of(fx: &Fixture, tag: &str, files: &Files) -> GhRelease {
    let name = format!("KingKong-{tag}-windows-x64.zip");
    let data = std::fs::read(zip_of(fx, &format!("{tag}.zip"), files).await).unwrap();
    let url = format!(
        "https://github.com/TekRantGaming/king-kong-recompiled/releases/download/{tag}/{name}"
    );
    let asset = ReleaseAsset {
        name,
        size: data.len() as u64,
        browser_download_url: url.clone(),
        digest: Some(format!("sha256:{}", sha(&data))),
    };
    fx.served.lock().unwrap().insert(url, data);
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: None,
        prerelease: false,
        draft: false,
        body: None,
        html_url: String::new(),
        assets: vec![asset],
    }
}

fn exists(path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn staging_of(dir: &Path) -> PathBuf {
    PathBuf::from(format!("{}.staging", s(dir)))
}

/// A failed attempt's leftover (what the user's PC had): a staging folder holding only the app.asar.
fn leftover_staging(dir: &Path) {
    let file = under(&staging_of(dir), ASAR);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, tiny_asar()).unwrap();
}

async fn extracts_the_app_asar_as_a_file(asar: Vec<u8>) {
    let fx = Fixture::new();
    let files: Files = vec![
        (format!("Game/{ASAR}"), asar.clone()),
        ("Game/game.exe".to_string(), b"x".to_vec()),
    ];
    let zip = zip_of(&fx, "x.zip", &files).await;
    let dest = fx.tmp().join("out");
    extract_zip(&zip, &dest, None, ZipOptions::default())
        .await
        .unwrap();
    let st = std::fs::symlink_metadata(under(&dest.join("Game"), ASAR)).unwrap();
    assert!(st.is_file());
    assert_eq!(st.len(), asar.len() as u64);
    fx.finish().await;
}

async fn walks_sizes_and_finds_the_game_program_in_a_tree_holding_it(asar: Vec<u8>) {
    let fx = Fixture::new();
    let files = king_kong_files(&fx, &asar, "v1").await;
    let dir = fx.tmp().join("tree");
    for (rel, data) in &files {
        let path = under(&dir, rel.strip_prefix("KingKong/").unwrap_or(rel));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
    }
    let listed = list_files(&dir, ListFilesOptions::default()).await;
    let asar_info = listed.iter().find(|f| f.key == ASAR);
    assert_eq!(asar_info.map(|f| f.size), Some(asar.len() as u64));
    assert_eq!(dir_size(&dir).await, total_bytes(&files));
    assert_eq!(
        find_exe(&dir, None, &entry()).await.as_deref(),
        Some("king_kong.exe")
    );
    fx.finish().await;
}

async fn installs_cleaning_a_failed_attempts_staging_leftover_updates_uninstalls(asar: Vec<u8>) {
    let fx = Fixture::new();
    let entry = entry();
    let dir = fx.root.join(safe_recomp_folder(&entry));
    leftover_staging(&dir);
    let v1 = king_kong_files(&fx, &asar, "v2.1.3").await;
    let rec: InstalledRecomp = install_recomp(
        &entry,
        &release_of(&fx, "v2.1.3", &v1).await,
        None,
        &fx.deps(None),
    )
    .await
    .unwrap();
    assert_eq!(rec.dir, s(&dir));
    assert_eq!(rec.exe.as_deref(), Some("king_kong.exe"));
    assert!(rec.release_files.iter().any(|f| f == ASAR));
    assert!(rec
        .release_files
        .iter()
        .any(|f| f == "update-extra-files.zip"));
    let st = std::fs::symlink_metadata(under(&dir, ASAR)).unwrap();
    assert!(st.is_file());
    assert_eq!(st.len(), asar.len() as u64);
    assert_eq!(rec.disk_bytes, Some(total_bytes(&v1)));
    assert!(!exists(staging_of(&dir)));
    assert_eq!(
        fx.progress().last().map(|p| p.phase),
        Some(RecompProgressPhase::Done)
    );
    // Nothing kept the archive open: its folders can still be renamed.
    std::fs::rename(dir.join("launcher"), dir.join("launcher-moved")).unwrap();
    std::fs::rename(dir.join("launcher-moved"), dir.join("launcher")).unwrap();

    // An update lays the new release over it (the app.asar replaced, in place).
    let mut bigger = asar.clone();
    bigger.extend_from_slice(b"v2");
    let v2 = king_kong_files(&fx, &bigger, "v2.2.0").await;
    let rec2 = install_recomp(
        &entry,
        &release_of(&fx, "v2.2.0", &v2).await,
        Some(&rec),
        &fx.deps(None),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::symlink_metadata(under(&dir, ASAR)).unwrap().len(),
        bigger.len() as u64
    );
    assert_eq!(rec2.exe.as_deref(), Some("king_kong.exe"));
    assert!(!exists(staging_of(&dir)));

    uninstall_recomp(&rec2, &fx.deps(None)).await.unwrap();
    assert!(!exists(&dir));
    fx.finish().await;
}

/// `describe.each`: the same tests for a release holding each kind of app.asar.
macro_rules! asar_cases {
    ($module:ident, $make:expr) => {
        mod $module {
            use super::*;

            #[tokio::test]
            async fn extracts_the_app_asar_as_a_file() {
                super::extracts_the_app_asar_as_a_file($make()).await;
            }

            #[tokio::test]
            async fn walks_sizes_and_finds_the_game_program_in_a_tree_holding_it() {
                super::walks_sizes_and_finds_the_game_program_in_a_tree_holding_it($make()).await;
            }

            #[tokio::test]
            async fn installs_cleaning_a_failed_attempts_staging_leftover_updates_uninstalls() {
                super::installs_cleaning_a_failed_attempts_staging_leftover_updates_uninstalls(
                    $make(),
                )
                .await;
            }
        }
    };
}

asar_cases!(a_release_holding_a_valid_electron_archive, tiny_asar);
asar_cases!(
    a_release_holding_a_file_named_app_asar_that_is_not_an_archive,
    not_an_asar
);

/// A removal of a staging folder that never ends (what Node's rm did on a folder whose app.asar Electron held open);
/// any other path is removed as usual. Counts the staging removals started.
fn never_ending_staging_removal(started: Arc<Mutex<Vec<String>>>) -> RemoveForTests {
    Arc::new(move |path: PathBuf| {
        if s(&path).ends_with(".staging") {
            started.lock().unwrap().push(s(&path));
            futures::future::pending().boxed()
        } else {
            async move { rm(&path, RM_TREE).await }.boxed()
        }
    })
}

#[tokio::test]
async fn an_install_that_cannot_clean_up_fails_with_the_folder_named_instead_of_hanging_and_reports_the_failure(
) {
    let fx = Fixture::new();
    let entry = entry();
    let dir = fx.root.join(safe_recomp_folder(&entry));
    leftover_staging(&dir);
    let files = king_kong_files(&fx, &tiny_asar(), "v2.1.3").await;
    let rel = release_of(&fx, "v2.1.3", &files).await;
    let removals = Arc::new(Mutex::new(Vec::new()));
    REMOVE_FOR_TESTS
        .with(|cell| *cell.borrow_mut() = Some(never_ending_staging_removal(removals.clone())));
    let started = Instant::now();
    let err = install_recomp(&entry, &rel, None, &fx.deps(Some(50)))
        .await
        .unwrap_err();
    let staging = s(staging_of(&dir));
    assert!(err.to_string().contains(&staging), "{err}");
    assert!(started.elapsed().as_millis() < 10_000);
    let last = fx.progress().pop().unwrap();
    assert_eq!(last.phase, RecompProgressPhase::Failed);
    assert!(last.message.unwrap_or_default().contains(&staging));
    fx.finish().await;
}

#[tokio::test]
async fn a_retry_while_an_earlier_removal_still_runs_waits_for_that_removal_instead_of_downloading_or_unpacking_beside_it(
) {
    let fx = Fixture::new();
    let entry = entry();
    let dir = fx.root.join(safe_recomp_folder(&entry));
    leftover_staging(&dir);
    let files = king_kong_files(&fx, &tiny_asar(), "v2.1.3").await;
    let rel = release_of(&fx, "v2.1.3", &files).await;
    let staging_removals = Arc::new(Mutex::new(Vec::new()));
    REMOVE_FOR_TESTS.with(|cell| {
        *cell.borrow_mut() = Some(never_ending_staging_removal(staging_removals.clone()))
    });
    let staging = s(staging_of(&dir));
    let err = install_recomp(&entry, &rel, None, &fx.deps(Some(50)))
        .await
        .unwrap_err();
    assert!(err.to_string().contains(&staging), "{err}");
    fx.progress.lock().unwrap().clear();
    let started = Instant::now();
    let err = install_recomp(&entry, &rel, None, &fx.deps(Some(50)))
        .await
        .unwrap_err();
    assert!(err.to_string().contains(&staging), "{err}");
    assert!(started.elapsed().as_millis() < 10_000);
    // One removal of the staging folder in all: neither the failed install's clean-up nor the retry started another.
    assert_eq!(staging_removals.lock().unwrap().len(), 1);
    let progress = fx.progress();
    assert!(!progress
        .iter()
        .any(|p| p.phase == RecompProgressPhase::Downloading));
    assert_eq!(
        progress.last().map(|p| p.phase),
        Some(RecompProgressPhase::Failed)
    );
    fx.finish().await;
}
