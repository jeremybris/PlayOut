//! Port of `src/main/recomp/import-run.test.ts`.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::recomp::{
    InstalledRecomp, InstalledRecompVerified, RecompCatalogFetchedAt, RecompEntry, RecompExeChosen,
    RecompImportLauncher, RecompImportMatch, RecompImportPhase, RecompImportProgress,
    RecompImportRequest,
};
use serde_json::json;
use tempfile::TempDir;

use super::assets::ReleaseAsset;
use super::catalog::RecompCatalog;
use super::gamefiles::DeveloperProfile;
use super::import_run::{
    create_recomp_importer, FreeSpaceFn, ImportProcess, ImportProtectedDirs, ImportRunDeps,
    RecompImporter,
};
use super::install::safe_recomp_folder;
use super::releases::GhRelease;
use super::service::{stub_entry, version_unknown};
use super::state::{
    create_recomp_state, default_cloud_state, recomp_playout_dir, RecompManifest, RecompState,
    RecompUpdateFn,
};
use crate::emulation::emulation_move::fs_hooks::{self, FsHooks};
use crate::emulation::emulation_move::{staging_dir, LinkKind};
use crate::logger::Logger;
use crate::util::fs::{io_error_from_code, RenameFn};

struct Ctx {
    tmp: TempDir,
    root: PathBuf,
}

impl Ctx {
    fn tmp(&self) -> &Path {
        self.tmp.path()
    }
}

async fn ctx() -> Ctx {
    let tmp = tempfile::Builder::new()
        .prefix("recomp-import-run-")
        .tempdir()
        .expect("a temp folder");
    let root = tmp.path().join("Recompilations");
    tokio::fs::create_dir_all(&root).await.expect("mkdir");
    Ctx { tmp, root }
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

async fn exists(path: impl AsRef<Path>) -> bool {
    tokio::fs::symlink_metadata(path.as_ref()).await.is_ok()
}

async fn read(path: impl AsRef<Path>) -> String {
    tokio::fs::read_to_string(path.as_ref())
        .await
        .expect("read")
}

fn s(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn request(folder: impl AsRef<Path>, recomp_id: &str) -> RecompImportRequest {
    RecompImportRequest {
        folder: s(folder),
        recomp_id: recomp_id.to_string(),
    }
}

const SKATE: &str = "github:someone/skate1recompiled";
const ZELDA: &str = "github:zelda64recomp/zelda64recomp";

fn sha() -> String {
    "b".repeat(64)
}

fn entry(id: &str, repo: &str, name: &str) -> RecompEntry {
    RecompEntry {
        repo: repo.to_string(),
        name: name.to_string(),
        game: name.to_string(),
        ..stub_entry(id, None)
    }
}

fn entries() -> Vec<RecompEntry> {
    vec![
        entry(SKATE, "someone/Skate1Recompiled", "Skate 1 Recompiled"),
        entry(ZELDA, "Zelda64Recomp/Zelda64Recomp", "Zelda 64 Recompiled"),
    ]
}

fn catalog() -> RecompCatalog {
    let entries = entries();
    RecompCatalog {
        by_repo: entries
            .iter()
            .map(|e| {
                (
                    format!("github:{}", e.repo).to_lowercase(),
                    vec![e.id.clone()],
                )
            })
            .collect(),
        entries: entries.into_iter().map(|e| (e.id.clone(), e)).collect(),
        titles: IndexMap::new(),
        by_rl: Some(IndexMap::from([(
            "zelda64recomp".to_string(),
            vec![ZELDA.to_string()],
        )])),
        fetched_at: RecompCatalogFetchedAt {
            decomp_buddy: None,
            recomplauncher: None,
        },
        offline: Vec::new(),
    }
}

fn release(tag: &str, asset: &str, sha: &str) -> GhRelease {
    GhRelease {
        tag_name: tag.to_string(),
        name: Some(tag.to_string()),
        published_at: Some("2026-10-02T00:00:00Z".to_string()),
        prerelease: false,
        draft: false,
        body: None,
        html_url: String::new(),
        assets: vec![ReleaseAsset {
            name: asset.to_string(),
            size: 1234,
            browser_download_url: "https://x/y.zip".to_string(),
            digest: Some(format!("sha256:{sha}")),
        }],
    }
}

/// `{ id, dir, tag } as InstalledRecomp`: a record of which only those matter.
fn installed_stub(id: &str, dir: impl AsRef<Path>, tag: &str) -> InstalledRecomp {
    InstalledRecomp {
        id: id.to_string(),
        dir: s(dir),
        tag: tag.to_string(),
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
        release_files: Vec::new(),
        auto_update: false,
        game_files: IndexMap::new(),
        save_paths: Vec::new(),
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

async fn set_installed(state: &Arc<dyn RecompState>, record: InstalledRecomp) {
    state
        .update(move |m: &mut RecompManifest| {
            m.installed.insert(record.id.clone(), record);
        })
        .await
        .expect("update");
}

/// A Quiver Launcher folder with Skate installed (and the program the player chose).
async fn quiver_skate(tmp: &Path) -> (PathBuf, PathBuf) {
    let quiver_root = tmp.join("Desktop").join("Quiver Launcher");
    file(quiver_root.join("QuiverLauncher.exe"), "x").await;
    file(
        quiver_root.join("apps.json"),
        &json!({
            "apps": [
                {
                    "name": "Skate",
                    "folderName": "Skate-Skate1Recompiled",
                    "repository": "someone/Skate1Recompiled"
                }
            ]
        })
        .to_string(),
    )
    .await;
    let folder = quiver_root.join("apps").join("Skate-Skate1Recompiled");
    file(folder.join("skate1.exe"), "game").await;
    file(folder.join("userdata").join("save.dat"), "my save").await;
    file(folder.join("version.txt"), "v0.2.0").await;
    file(
        folder.join("installed-build.txt"),
        &format!("Skate1-PC-v0.2.0.zip\n{}", sha()),
    )
    .await;
    file(
        folder.join("selected_executable.txt"),
        &s(folder.join("skate1.exe")),
    )
    .await;
    (quiver_root, folder)
}

/// A RecompLauncher library with Zelda installed (it records no version).
async fn rl_zelda(tmp: &Path) -> PathBuf {
    let lib = tmp.join("Recomp Library");
    mkdir(lib.join(".staging")).await;
    let folder = lib.join("zelda64recomp");
    file(folder.join("Zelda64Recompiled.exe"), "zelda").await;
    file(folder.join("saves").join("slot1.bin"), "save").await;
    folder
}

type ProfileFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Option<DeveloperProfile>>> + Send + Sync>;

type ReleasesFn = Arc<dyn Fn(&RecompEntry) -> Vec<GhRelease> + Send + Sync>;
type ProcessesFn = Arc<dyn Fn() -> anyhow::Result<Vec<ImportProcess>> + Send + Sync>;

fn profile_fn<F>(f: F) -> ProfileFn
where
    F: Fn() -> BoxFuture<'static, anyhow::Result<Option<DeveloperProfile>>> + Send + Sync + 'static,
{
    Arc::new(f)
}

fn releases_fn<F>(f: F) -> ReleasesFn
where
    F: Fn(&RecompEntry) -> Vec<GhRelease> + Send + Sync + 'static,
{
    Arc::new(f)
}

fn processes_fn<F>(f: F) -> ProcessesFn
where
    F: Fn() -> anyhow::Result<Vec<ImportProcess>> + Send + Sync + 'static,
{
    Arc::new(f)
}

/// The dependencies of one importer: what `setup(over)` built in the TypeScript.
struct TestDeps {
    root: PathBuf,
    state: Arc<dyn RecompState>,
    catalog: Arc<RecompCatalog>,
    busy: Arc<dyn Fn() -> bool + Send + Sync>,
    processes: ProcessesFn,
    protected_dirs: Option<ImportProtectedDirs>,
    releases_of: ReleasesFn,
    read_profile: ProfileFn,
    after_import: Arc<Mutex<Vec<Vec<String>>>>,
    events: Arc<Mutex<Vec<RecompImportProgress>>>,
    log: Logger,
    rename: Option<RenameFn>,
    /// What `freeSpace` answers.
    free: Option<u64>,
}

#[async_trait]
impl ImportRunDeps for TestDeps {
    async fn root(&self) -> anyhow::Result<PathBuf> {
        Ok(self.root.clone())
    }

    async fn state(&self) -> anyhow::Result<Arc<dyn RecompState>> {
        Ok(Arc::clone(&self.state))
    }

    fn catalog(&self) -> Option<Arc<RecompCatalog>> {
        Some(Arc::clone(&self.catalog))
    }

    fn busy(&self, _id: &str) -> bool {
        (self.busy)()
    }

    async fn processes(&self) -> Option<anyhow::Result<Vec<ImportProcess>>> {
        Some((self.processes)())
    }

    async fn protected_dirs(&self) -> Option<anyhow::Result<ImportProtectedDirs>> {
        self.protected_dirs.clone().map(Ok)
    }

    async fn releases_of(&self, entry: &RecompEntry) -> anyhow::Result<Vec<GhRelease>> {
        Ok((self.releases_of)(entry))
    }

    async fn read_profile(&self, _dir: &Path) -> anyhow::Result<Option<DeveloperProfile>> {
        (self.read_profile)().await
    }

    async fn after_import(&self, ids: &[String]) -> anyhow::Result<()> {
        self.after_import.lock().push(ids.to_vec());
        Ok(())
    }

    fn emit(&self, p: RecompImportProgress) {
        self.events.lock().push(p);
    }

    fn log(&self) -> &Logger {
        &self.log
    }

    fn rename(&self) -> Option<RenameFn> {
        self.rename.clone()
    }

    fn free_space(&self) -> Option<FreeSpaceFn> {
        let free = self.free;
        Some(Arc::new(
            move |_dir: &Path| -> BoxFuture<'static, Option<u64>> { async move { free }.boxed() },
        ))
    }
}

struct Harness {
    importer: RecompImporter,
    state: Arc<dyn RecompState>,
    events: Arc<Mutex<Vec<RecompImportProgress>>>,
    after_import: Arc<Mutex<Vec<Vec<String>>>>,
    procs: Arc<Mutex<Vec<ImportProcess>>>,
}

fn setup(root: &Path, over: impl FnOnce(&mut TestDeps)) -> Harness {
    let procs: Arc<Mutex<Vec<ImportProcess>>> = Arc::new(Mutex::new(Vec::new()));
    let listed = Arc::clone(&procs);
    let mut deps = TestDeps {
        root: root.to_path_buf(),
        state: create_recomp_state(root),
        catalog: Arc::new(catalog()),
        busy: Arc::new(|| false),
        processes: processes_fn(move || Ok(listed.lock().clone())),
        protected_dirs: None,
        releases_of: releases_fn(|e| {
            if e.id == SKATE {
                vec![
                    release("v0.2.0", "Skate1-PC-v0.2.0.zip", &sha()),
                    release("v0.3.0", "Skate1-PC-v0.3.0.zip", &"c".repeat(64)),
                ]
            } else {
                vec![release("v1.2.2", "z.zip", &sha())]
            }
        }),
        read_profile: profile_fn(|| async { Ok(None) }.boxed()),
        after_import: Arc::new(Mutex::new(Vec::new())),
        events: Arc::new(Mutex::new(Vec::new())),
        log: Logger::silent(),
        rename: None,
        free: None,
    };
    over(&mut deps);
    let state = Arc::clone(&deps.state);
    let events = Arc::clone(&deps.events);
    let after_import = Arc::clone(&deps.after_import);
    Harness {
        importer: create_recomp_importer(Arc::new(deps)),
        state,
        events,
        after_import,
        procs,
    }
}

/// `fs.rename`, except that moving `folder` fails as a move to another drive does when `cross_drive`.
fn rename_as_on_another_drive(folder: &Path, cross_drive: bool) -> RenameFn {
    let folder = folder.to_path_buf();
    Arc::new(
        move |from: &Path, to: &Path| -> BoxFuture<'static, io::Result<()>> {
            let (from, to) = (from.to_path_buf(), to.to_path_buf());
            let refuse = cross_drive && from == folder;
            async move {
                if refuse {
                    return Err(io_error_from_code("EXDEV"));
                }
                tokio::fs::rename(&from, &to).await
            }
            .boxed()
        },
    )
}

fn zelda_target(root: &Path) -> PathBuf {
    root.join(safe_recomp_folder(&entries()[1]))
}

fn journal_file(root: &Path) -> PathBuf {
    recomp_playout_dir(root).join("import-journal.json")
}

async fn read_journal_file(root: &Path) -> Vec<serde_json::Value> {
    if !exists(journal_file(root)).await {
        return Vec::new();
    }
    let data: serde_json::Value =
        serde_json::from_str(&read(journal_file(root)).await).expect("the journal");
    data["entries"].as_array().cloned().unwrap_or_default()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn wait_for(ok: impl Fn() -> bool) {
    for _ in 0..250 {
        if ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ok());
}

// --- recomp import: preview -----------------------------------------------------------------------------------------

#[tokio::test]
async fn lists_what_it_found_with_the_pick_the_version_the_size_and_where_it_goes_nothing_moves() {
    let cx = ctx().await;
    let (_, folder) = quiver_skate(cx.tmp()).await;
    let zelda = rl_zelda(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    let scan = h
        .importer
        .scan(&[
            s(cx.tmp().join("Desktop").join("Quiver Launcher")),
            s(cx.tmp().join("Recomp Library")),
        ])
        .await
        .expect("scan");
    let rows: Vec<(
        RecompImportLauncher,
        RecompImportMatch,
        Option<&str>,
        Option<&str>,
    )> = scan
        .items
        .iter()
        .map(|i| {
            (
                i.launcher,
                i.match_,
                i.recomp_id.as_deref(),
                i.version.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                RecompImportLauncher::Quiver,
                RecompImportMatch::Repo,
                Some(SKATE),
                Some("v0.2.0")
            ),
            (
                RecompImportLauncher::Recomplauncher,
                RecompImportMatch::LauncherId,
                Some(ZELDA),
                None
            ),
        ]
    );
    let skate = &scan.items[0];
    assert!(skate.bytes.is_some_and(|bytes| bytes > 0));
    assert!(!skate.choices[0].installed);
    assert!(!skate.choices[0].target_taken);
    assert_eq!(
        skate.choices[0].target,
        s(cx.root.join(safe_recomp_folder(&entries()[0])))
    );
    assert!(scan.items[1].notes.join(" ").contains("Version unknown"));
    let mut ids: Vec<&str> = scan.catalog.iter().map(|c| c.id.as_str()).collect();
    ids.sort();
    let mut expected = vec![SKATE, ZELDA];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(exists(&folder).await);
    assert!(exists(&zelda).await);
}

#[tokio::test]
async fn refuses_a_folder_a_running_program_was_started_from_and_while_the_other_launcher_is_open()
{
    let cx = ctx().await;
    let (_, folder) = quiver_skate(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    h.procs.lock().push(ImportProcess {
        name: "skate1.exe".to_string(),
        path: Some(s(folder.join("skate1.exe"))),
    });
    let scan = h.importer.scan(&[s(&folder)]).await.expect("scan");
    let blocked = scan.items[0].blocked.clone().unwrap_or_default();
    assert!(blocked.contains("skate1.exe is running"), "{blocked}");
    *h.procs.lock() = vec![ImportProcess {
        name: "QuiverLauncher.exe".to_string(),
        path: Some("C:\\elsewhere\\QuiverLauncher.exe".to_string()),
    }];
    let scan = h.importer.scan(&[s(&folder)]).await.expect("scan");
    let blocked = scan.items[0].blocked.clone().unwrap_or_default();
    assert!(blocked.contains("Quiver Launcher is open"), "{blocked}");
    // The move checks again: still refused, nothing moved.
    let result = h
        .importer
        .run(&[request(&folder, SKATE)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("Quiver Launcher is open"));
    assert!(exists(&folder).await);
}

#[tokio::test]
async fn never_takes_the_recompilations_folder_or_what_is_in_it() {
    let cx = ctx().await;
    file(
        cx.root.join("Other (x)").join("decomp-buddy.json"),
        &json!({ "repo": "a/b", "target": "windows" }).to_string(),
    )
    .await;
    let h = setup(&cx.root, |_| {});
    assert!(h
        .importer
        .scan(&[s(&cx.root)])
        .await
        .expect("scan")
        .items
        .is_empty());
    assert!(h
        .importer
        .scan(&[s(cx.root.join("Other (x)"))])
        .await
        .expect("scan")
        .items
        .is_empty());
}

// --- recomp import: moving ------------------------------------------------------------------------------------------

#[tokio::test]
async fn same_drive_renames_the_folder_in_writes_the_record_keeps_the_players_choice_and_saves_updates_settings_files(
) {
    let cx = ctx().await;
    let (_, folder) = quiver_skate(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    h.importer.scan(&[s(&folder)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&folder, SKATE)])
        .await
        .expect("run");
    let target = cx.root.join(safe_recomp_folder(&entries()[0]));
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.imported.len(), 1);
    let imported = &result.imported[0];
    assert_eq!(imported.recomp_id, SKATE);
    assert_eq!(imported.dir, s(&target));
    assert!(imported.renamed);
    assert_eq!(imported.left_in_old, 0);
    assert!(imported.version_known);
    assert!(!exists(&folder).await);
    assert_eq!(
        read(target.join("userdata").join("save.dat")).await,
        "my save"
    );
    let rec = h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .get(SKATE)
        .cloned()
        .expect("the record");
    assert_eq!(rec.dir, s(&target));
    assert_eq!(rec.tag, "v0.2.0");
    assert_eq!(rec.published_at.as_deref(), Some("2026-10-02T00:00:00Z"));
    assert_eq!(rec.asset, "Skate1-PC-v0.2.0.zip");
    assert_eq!(rec.sha256, sha());
    assert_eq!(rec.verified, InstalledRecompVerified::Github);
    assert_eq!(rec.exe.as_deref(), Some("skate1.exe"));
    assert_eq!(rec.exe_chosen, Some(RecompExeChosen::User));
    assert_eq!(
        rec.auto_exe.clone().flatten().as_deref(),
        Some("skate1.exe")
    );
    assert!(rec.release_files.is_empty());
    assert!(!rec.auto_update);
    assert_eq!(rec.cloud, default_cloud_state());
    let from = rec.imported.as_ref().expect("imported");
    assert_eq!(from.from, RecompImportLauncher::Quiver);
    assert_eq!(from.from_dir, s(&folder));
    assert!(from.version_known);
    assert_eq!(
        read(target.join("selected_executable.txt")).await,
        s(target.join("skate1.exe"))
    );
    assert_eq!(*h.after_import.lock(), vec![vec![SKATE.to_string()]]);
    let last = h.events.lock().last().cloned().expect("an event");
    assert_eq!(last.phase, RecompImportPhase::Done);
    assert_eq!(last.index, 1);
    assert_eq!(last.total, 1);
    assert!(!exists(journal_file(&cx.root)).await);
}

#[tokio::test]
async fn a_version_playout_cannot_find_among_the_releases_is_recorded_as_unknown() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(!result.imported[0].version_known);
    let rec = h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .get(ZELDA)
        .cloned()
        .expect("the record");
    assert_eq!(rec.tag, "");
    assert_eq!(rec.exe.as_deref(), Some("Zelda64Recompiled.exe"));
    assert_eq!(rec.verified, InstalledRecompVerified::Unverified);
    assert!(version_unknown(&rec));
    let mut known = rec.clone();
    if let Some(imported) = known.imported.as_mut() {
        imported.version_known = true;
    }
    assert!(!version_unknown(&known));
    let mut own = rec.clone();
    own.imported = None;
    assert!(!version_unknown(&own));
}

#[tokio::test]
async fn another_drive_copies_checks_records_then_deletes_the_old_folder() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let rename = rename_as_on_another_drive(&zelda, true);
    let h = setup(&cx.root, |d| d.rename = Some(rename));
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert!(!result.imported[0].renamed);
    assert_eq!(result.imported[0].left_in_old, 0);
    let target = PathBuf::from(
        h.state
            .read()
            .await
            .expect("read")
            .installed
            .get(ZELDA)
            .expect("the record")
            .dir
            .clone(),
    );
    assert_eq!(read(target.join("saves").join("slot1.bin")).await, "save");
    assert!(!exists(&zelda).await);
    assert!(!exists(staging_dir(&target)).await);
    let phases: Vec<RecompImportPhase> = h.events.lock().iter().map(|e| e.phase).collect();
    for phase in [
        RecompImportPhase::Copying,
        RecompImportPhase::Verifying,
        RecompImportPhase::Switching,
    ] {
        assert!(phases.contains(&phase), "{phase:?} in {phases:?}");
    }
}

#[tokio::test]
async fn another_drive_without_room_nothing_is_copied() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let rename = rename_as_on_another_drive(&zelda, true);
    let h = setup(&cx.root, |d| {
        d.rename = Some(rename);
        d.free = Some(10);
    });
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(
        result.failed[0].message.contains("Not enough free space"),
        "{}",
        result.failed[0].message
    );
    assert!(exists(&zelda).await);
    assert!(!h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .contains_key(ZELDA));
}

/// A manifest that reads, and whose every write fails.
struct FailingState {
    real: Arc<dyn RecompState>,
}

#[async_trait]
impl RecompState for FailingState {
    async fn read(&self) -> anyhow::Result<RecompManifest> {
        self.real.read().await
    }

    async fn update_boxed<'f>(&self, _f: RecompUpdateFn<'f>) -> anyhow::Result<RecompManifest> {
        Err(anyhow!("disk full"))
    }
}

#[tokio::test]
async fn a_record_that_cannot_be_written_puts_the_folder_back_same_drive_and_another_drive() {
    let cx = ctx().await;
    for cross_drive in [false, true] {
        let zelda = rl_zelda(cx.tmp()).await;
        let failing: Arc<dyn RecompState> = Arc::new(FailingState {
            real: create_recomp_state(&cx.root),
        });
        let rename = rename_as_on_another_drive(&zelda, cross_drive);
        let h = setup(&cx.root, |d| {
            d.state = failing;
            d.rename = Some(rename);
        });
        h.importer.scan(&[s(&zelda)]).await.expect("scan");
        let result = h
            .importer
            .run(&[request(&zelda, ZELDA)])
            .await
            .expect("run");
        assert_eq!(result.failed[0].message, "disk full");
        assert_eq!(read(zelda.join("saves").join("slot1.bin")).await, "save");
        let target = zelda_target(&cx.root);
        assert!(!exists(&target).await);
        assert!(!exists(staging_dir(&target)).await);
        assert!(!exists(journal_file(&cx.root)).await);
    }
}

#[tokio::test]
async fn never_over_an_install_already_installed_or_something_in_the_target_folder() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    set_installed(
        &h.state,
        installed_stub(ZELDA, cx.tmp().join("elsewhere"), "v1"),
    )
    .await;
    let scan = h.importer.scan(&[s(&zelda)]).await.expect("scan");
    assert!(scan.items[0].choices[0].installed);
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("already installed"));
    assert!(exists(&zelda).await);

    h.state
        .update(|m: &mut RecompManifest| {
            m.installed.shift_remove(ZELDA);
        })
        .await
        .expect("update");
    let target = zelda_target(&cx.root);
    file(target.join("someone-elses.txt"), "x").await;
    let scan = h.importer.scan(&[s(&zelda)]).await.expect("scan");
    assert!(scan.items[0].choices[0].target_taken);
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("Something is already in"));
    assert!(exists(zelda.join("Zelda64Recompiled.exe")).await);
    let mut names: Vec<String> = Vec::new();
    let mut listing = tokio::fs::read_dir(&target).await.expect("readdir");
    while let Some(entry) = listing.next_entry().await.expect("entry") {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    assert_eq!(names, ["someone-elses.txt"]);
}

#[tokio::test]
async fn only_moves_folders_from_the_last_preview_each_recompilation_once() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let (_, folder) = quiver_skate(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("not in the list"));
    h.importer
        .scan(&[s(&zelda), s(&folder)])
        .await
        .expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA), request(&folder, ZELDA)])
        .await
        .expect("run");
    assert_eq!(result.imported.len(), 1);
    assert!(result.failed[0].message.contains("chosen for two folders"));
    assert!(exists(&folder).await);
}

#[tokio::test]
async fn stop_what_was_not_started_stays_where_it_is() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let (_, folder) = quiver_skate(cx.tmp()).await;
    let importer_ref: Arc<Mutex<Option<RecompImporter>>> = Arc::new(Mutex::new(None));
    let stopper = Arc::clone(&importer_ref);
    let h = setup(&cx.root, |d| {
        d.releases_of = releases_fn(move |_| {
            if let Some(importer) = stopper.lock().as_ref() {
                importer.cancel();
            }
            Vec::new()
        });
    });
    *importer_ref.lock() = Some(h.importer.clone());
    h.importer
        .scan(&[s(&zelda), s(&folder)])
        .await
        .expect("scan");
    // Skate's release is looked up (and Stop pressed meanwhile) before anything moves.
    let result = h
        .importer
        .run(&[request(&folder, SKATE), request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.imported.is_empty());
    assert_eq!(result.not_started, [s(&folder), s(&zelda)]);
    assert!(exists(&zelda).await);
    assert!(exists(&folder).await);
    *importer_ref.lock() = None;
}

// --- recomp import: an interrupted import ---------------------------------------------------------------------------

#[tokio::test]
async fn puts_a_renamed_folder_back_removes_a_partial_copy_finishes_a_recorded_one() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let renamed_to = cx.root.join("Zelda (z)");
    tokio::fs::rename(&zelda, &renamed_to)
        .await
        .expect("rename");
    let stage = staging_dir(cx.root.join("Copy (c)"));
    file(stage.join("half.bin"), "x").await;
    let copied_from = cx.tmp().join("Old Copy");
    let copied_to = cx.root.join("Done (d)");
    file(copied_from.join("same.bin"), "same").await;
    file(copied_to.join("same.bin"), "same").await;
    let t = std::fs::metadata(copied_from.join("same.bin"))
        .and_then(|st| st.modified())
        .expect("mtime");
    std::fs::File::options()
        .write(true)
        .open(copied_to.join("same.bin"))
        .and_then(|f| f.set_modified(t))
        .expect("utimes");
    let state = create_recomp_state(&cx.root);
    set_installed(&state, installed_stub(SKATE, &copied_to, "v1")).await;
    mkdir(recomp_playout_dir(&cx.root)).await;
    file(
        journal_file(&cx.root),
        &json!({
            "version": 1,
            "entries": [
                { "from": s(&zelda), "to": s(&renamed_to), "recompId": ZELDA, "phase": "renamed", "since": now_ms() },
                {
                    "from": s(cx.tmp().join("gone")),
                    "to": s(cx.root.join("Copy (c)")),
                    "recompId": "github:a/b",
                    "phase": "copying",
                    "since": now_ms()
                },
                { "from": s(&copied_from), "to": s(&copied_to), "recompId": SKATE, "phase": "cleaning", "since": 0 }
            ]
        })
        .to_string(),
    )
    .await;
    let h = setup(&cx.root, |d| d.state = Arc::clone(&state));
    h.importer.recover().await.expect("recover");
    assert!(exists(zelda.join("Zelda64Recompiled.exe")).await);
    assert!(!exists(&renamed_to).await);
    assert!(!exists(&stage).await);
    assert!(!exists(copied_from.join("same.bin")).await);
    assert_eq!(read(copied_to.join("same.bin")).await, "same");
    assert!(!exists(journal_file(&cx.root)).await);
}

// --- recomp import: review fixes ------------------------------------------------------------------------------------

/// A manifest whose next read waits for `gate` once `hold` is set.
struct GatedState {
    real: Arc<dyn RecompState>,
    hold: AtomicBool,
    gate: tokio::sync::Notify,
}

#[async_trait]
impl RecompState for GatedState {
    async fn read(&self) -> anyhow::Result<RecompManifest> {
        if self.hold.swap(false, Ordering::SeqCst) {
            self.gate.notified().await;
        }
        self.real.read().await
    }

    async fn update_boxed<'f>(&self, f: RecompUpdateFn<'f>) -> anyhow::Result<RecompManifest> {
        self.real.update_boxed(f).await
    }
}

#[tokio::test]
async fn an_import_waits_for_the_start_up_recovery_which_never_removes_its_journal_entry() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    file(
        journal_file(&cx.root),
        &json!({
            "version": 1,
            "entries": [
                {
                    "from": s(cx.tmp().join("gone")),
                    "to": s(cx.root.join("Old (o)")),
                    "recompId": "github:a/b",
                    "phase": "copying",
                    "since": now_ms()
                }
            ]
        })
        .to_string(),
    )
    .await;
    let real = create_recomp_state(&cx.root);
    let gated = Arc::new(GatedState {
        real: Arc::clone(&real),
        hold: AtomicBool::new(false),
        gate: tokio::sync::Notify::new(),
    });
    let renamed = Arc::new(AtomicBool::new(false));
    let rename: RenameFn = {
        let renamed = Arc::clone(&renamed);
        Arc::new(
            move |a: &Path, b: &Path| -> BoxFuture<'static, io::Result<()>> {
                let (a, b) = (a.to_path_buf(), b.to_path_buf());
                let renamed = Arc::clone(&renamed);
                async move {
                    renamed.store(true, Ordering::SeqCst);
                    tokio::fs::rename(&a, &b).await
                }
                .boxed()
            },
        )
    };
    let st: Arc<dyn RecompState> = gated.clone();
    let h = setup(&cx.root, |d| {
        d.state = st;
        d.rename = Some(rename);
    });
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    gated.hold.store(true, Ordering::SeqCst);
    let recovering = h.importer.recover();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let running = {
        let importer = h.importer.clone();
        let items = vec![request(&zelda, ZELDA)];
        tokio::spawn(async move { importer.run(&items).await })
    };
    tokio::time::sleep(Duration::from_millis(60)).await;
    // Nothing moves while the recovery runs.
    assert!(!renamed.load(Ordering::SeqCst));
    gated.gate.notify_one();
    recovering.await.expect("recover");
    let result = running.await.expect("the run's task").expect("run");
    assert_eq!(result.imported.len(), 1);
    assert_eq!(
        real.read()
            .await
            .expect("read")
            .installed
            .get(ZELDA)
            .map(|rec| rec.dir.clone()),
        Some(s(zelda_target(&cx.root)))
    );
    assert!(read_journal_file(&cx.root).await.is_empty());
}

#[tokio::test]
async fn recovery_keeps_the_journal_entries_it_could_not_finish() {
    let cx = ctx().await;
    let from = cx.tmp().join("Lib").join("kept");
    let to = cx.root.join("Kept (k)");
    file(from.join("other.txt"), "something else made here").await;
    file(to.join("game.exe"), "MZ").await;
    file(
        journal_file(&cx.root),
        &json!({
            "version": 1,
            "entries": [
                { "from": s(&from), "to": s(&to), "recompId": "github:not/known", "phase": "renamed", "since": now_ms() }
            ]
        })
        .to_string(),
    )
    .await;
    let h = setup(&cx.root, |_| {});
    h.importer.recover().await.expect("recover");
    assert_eq!(read_journal_file(&cx.root).await.len(), 1);
    assert!(exists(to.join("game.exe")).await);
    assert!(exists(from.join("other.txt")).await);
}

/// An import stopped while it records the install (PlayOut closed then): the folder stands renamed.
async fn interrupted(cx: &Ctx, zelda: &Path) {
    let hung = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&hung);
    let first = setup(&cx.root, |d| {
        d.read_profile = profile_fn(move || {
            seen.store(true, Ordering::SeqCst);
            futures::future::pending().boxed()
        });
    });
    first.importer.scan(&[s(zelda)]).await.expect("scan");
    let importer = first.importer.clone();
    let items = vec![request(zelda, ZELDA)];
    // Never answered: the task ends with the test's runtime.
    tokio::spawn(async move {
        let _ = importer.run(&items).await;
    });
    wait_for(|| hung.load(Ordering::SeqCst)).await;
    assert!(exists(zelda_target(&cx.root)).await);
}

#[tokio::test]
async fn recovery_puts_a_renamed_folder_back_over_the_launchers_placeholder() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    interrupted(&cx, &zelda).await;
    file(zelda.join("Place app files here.txt"), "").await;
    let h = setup(&cx.root, |_| {});
    h.importer.recover().await.expect("recover");
    assert_eq!(read(zelda.join("saves").join("slot1.bin")).await, "save");
    assert!(!exists(zelda.join("Place app files here.txt")).await);
    assert!(!exists(zelda_target(&cx.root)).await);
    assert!(!h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .contains_key(ZELDA));
    assert!(read_journal_file(&cx.root).await.is_empty());
}

#[tokio::test]
async fn recovery_records_a_renamed_folder_where_it_is_when_its_old_place_holds_something_else_now()
{
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    interrupted(&cx, &zelda).await;
    file(zelda.join("new-install").join("game.exe"), "MZ").await;
    let h = setup(&cx.root, |_| {});
    h.importer.recover().await.expect("recover");
    let rec = h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .get(ZELDA)
        .cloned();
    assert_eq!(
        rec.as_ref().map(|rec| rec.dir.clone()),
        Some(s(zelda_target(&cx.root)))
    );
    assert_eq!(
        rec.as_ref()
            .and_then(|rec| rec.imported.as_ref())
            .map(|imported| imported.from),
        Some(RecompImportLauncher::Recomplauncher)
    );
    assert_eq!(
        read(zelda_target(&cx.root).join("saves").join("slot1.bin")).await,
        "save"
    );
    assert!(exists(zelda.join("new-install").join("game.exe")).await);
    assert!(read_journal_file(&cx.root).await.is_empty());
}

#[tokio::test]
async fn recovery_points_the_links_of_a_folder_it_puts_back_at_it_again() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    fs_hooks::real_symlink(
        &zelda.join("saves"),
        &zelda.join("saves-link"),
        LinkKind::Junction,
    )
    .await
    .expect("a junction");
    interrupted(&cx, &zelda).await;
    let h = setup(&cx.root, |_| {});
    h.importer.recover().await.expect("recover");
    assert_eq!(
        read(zelda.join("saves-link").join("slot1.bin")).await,
        "save"
    );
    assert!(read_journal_file(&cx.root).await.is_empty());
}

#[tokio::test]
async fn once_recorded_a_failure_after_the_move_never_reports_the_import_as_failed() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let journal = journal_file(&cx.root);
    let h = setup(&cx.root, |d| {
        d.read_profile = profile_fn(move || {
            let journal = journal.clone();
            async move {
                // The journal cannot be written any more (a folder where its file was).
                let _ = tokio::fs::remove_file(&journal).await;
                file(journal.join("x"), "x").await;
                Ok(None)
            }
            .boxed()
        });
    });
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert_eq!(
        h.state
            .read()
            .await
            .expect("read")
            .installed
            .get(ZELDA)
            .map(|rec| rec.dir.clone()),
        Some(s(zelda_target(&cx.root)))
    );
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.imported.len(), 1);
    assert_eq!(*h.after_import.lock(), vec![vec![ZELDA.to_string()]]);
}

#[tokio::test]
async fn an_install_started_in_playout_during_the_checks_stops_the_import_before_anything_moves() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    file(zelda.join("VERSION"), "1.2.2").await;
    let installing = Arc::new(AtomicBool::new(false));
    let importing_seen = Arc::new(AtomicBool::new(false));
    let importer_ref: Arc<Mutex<Option<RecompImporter>>> = Arc::new(Mutex::new(None));
    let h = {
        let busy = Arc::clone(&installing);
        let installing = Arc::clone(&installing);
        let importing_seen = Arc::clone(&importing_seen);
        let importer_ref = Arc::clone(&importer_ref);
        setup(&cx.root, |d| {
            d.busy = Arc::new(move || busy.load(Ordering::SeqCst));
            d.releases_of = releases_fn(move |_| {
                let importing = importer_ref
                    .lock()
                    .as_ref()
                    .is_some_and(|importer| importer.importing(ZELDA));
                importing_seen.store(importing, Ordering::SeqCst);
                installing.store(true, Ordering::SeqCst);
                Vec::new()
            });
        })
    };
    *importer_ref.lock() = Some(h.importer.clone());
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(importing_seen.load(Ordering::SeqCst));
    assert!(!h.importer.importing(ZELDA));
    assert!(result.imported.is_empty());
    assert!(
        result.failed[0].message.contains("installing or running"),
        "{}",
        result.failed[0].message
    );
    assert!(exists(zelda.join("saves").join("slot1.bin")).await);
    assert!(!h
        .state
        .read()
        .await
        .expect("read")
        .installed
        .contains_key(ZELDA));
    *importer_ref.lock() = None;
}

#[tokio::test]
async fn refuses_to_move_while_the_running_programs_cannot_be_listed_or_one_named_like_its_program_runs(
) {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let fail = Arc::new(AtomicBool::new(true));
    let procs: Arc<Mutex<Vec<ImportProcess>>> = Arc::new(Mutex::new(Vec::new()));
    let h = {
        let fail = Arc::clone(&fail);
        let procs = Arc::clone(&procs);
        setup(&cx.root, |d| {
            d.processes = processes_fn(move || {
                if fail.load(Ordering::SeqCst) {
                    return Err(anyhow!("access denied"));
                }
                Ok(procs.lock().clone())
            });
        })
    };
    let blocked_of = |scan: &playout_shared::recomp::RecompImportScan| -> String {
        scan.items[0].blocked.clone().unwrap_or_default()
    };
    let scan = h.importer.scan(&[s(&zelda)]).await.expect("scan");
    assert!(blocked_of(&scan).contains("could not check"));
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("could not check"));
    fail.store(false, Ordering::SeqCst);
    procs.lock().push(ImportProcess {
        name: "Zelda64Recompiled.exe".to_string(),
        path: None,
    });
    let scan = h.importer.scan(&[s(&zelda)]).await.expect("scan");
    assert!(blocked_of(&scan).contains("is running"));
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed[0].message.contains("is running"));
    assert!(exists(zelda.join("saves").join("slot1.bin")).await);
}

#[tokio::test]
async fn never_offers_or_moves_a_protected_folder_the_emulation_folder() {
    let cx = ctx().await;
    let docs = cx.tmp().join("Documents");
    let emu = docs.join("Emulation");
    file(emu.join("saves").join("memcard.ps2"), "card").await;
    let q = cx.tmp().join("Quiver Launcher");
    file(q.join("QuiverLauncher.exe"), "x").await;
    file(
        q.join("apps.json"),
        &json!({ "apps": [{ "folderName": "Emulation", "repository": "a/b" }] }).to_string(),
    )
    .await;
    file(
        q.join("settings.json"),
        &json!({ "AppsPath": s(&docs) }).to_string(),
    )
    .await;
    let protected = ImportProtectedDirs {
        inside: vec![s(&emu)],
        holds: vec![s(&docs)],
    };
    let h = setup(&cx.root, |d| d.protected_dirs = Some(protected));
    let scan = h.importer.scan(&[s(&q)]).await.expect("scan");
    let folders: Vec<&str> = scan.items.iter().map(|i| i.folder.as_str()).collect();
    assert_eq!(folders, [s(&emu)]);
    assert!(scan.items[0]
        .blocked
        .as_deref()
        .is_some_and(|blocked| blocked.contains("never moved")));
    let result = h.importer.run(&[request(&emu, ZELDA)]).await.expect("run");
    assert!(result.failed[0].message.contains("never moved"));
    assert_eq!(read(emu.join("saves").join("memcard.ps2")).await, "card");
}

#[tokio::test]
async fn a_file_link_that_cannot_be_made_again_is_reported_not_a_reason_to_put_the_app_back() {
    let cx = ctx().await;
    let zelda = rl_zelda(cx.tmp()).await;
    let link = zelda.join("last_run.log");
    if fs_hooks::real_symlink(
        &zelda.join("saves").join("slot1.bin"),
        &link,
        LinkKind::File,
    )
    .await
    .is_err()
    {
        return; // File links need Developer Mode or administrator rights on this PC.
    }
    let _hooks = fs_hooks::install(FsHooks {
        symlink: Some(Arc::new(
            |target: PathBuf,
             path: PathBuf,
             kind: LinkKind|
             -> BoxFuture<'static, io::Result<()>> {
                async move {
                    if kind == LinkKind::File {
                        return Err(io::Error::other("EPERM: not allowed"));
                    }
                    fs_hooks::real_symlink(&target, &path, kind).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    });
    let h = setup(&cx.root, |_| {});
    h.importer.scan(&[s(&zelda)]).await.expect("scan");
    let result = h
        .importer
        .run(&[request(&zelda, ZELDA)])
        .await
        .expect("run");
    assert!(result.failed.is_empty(), "{:?}", result.failed);
    assert_eq!(result.imported[0].links_not_fixed, 1);
    assert_eq!(
        h.state
            .read()
            .await
            .expect("read")
            .installed
            .get(ZELDA)
            .map(|rec| rec.dir.clone()),
        Some(s(zelda_target(&cx.root)))
    );
}

#[tokio::test]
async fn a_recompilation_installed_with_both_launchers_starts_chosen_on_one_row_only() {
    let cx = ctx().await;
    quiver_skate(cx.tmp()).await;
    let lib = cx.tmp().join("Recomp Library");
    mkdir(lib.join(".backups")).await;
    let rl_skate = lib.join("skate1recompiled");
    file(rl_skate.join("skate1.exe"), "game").await;
    file(
        rl_skate.join("recomplauncher.json"),
        &json!({ "repo": "someone/Skate1Recompiled" }).to_string(),
    )
    .await;
    let h = setup(&cx.root, |_| {});
    let scan = h
        .importer
        .scan(&[s(cx.tmp().join("Desktop").join("Quiver Launcher")), s(&lib)])
        .await
        .expect("scan");
    let skates: Vec<_> = scan
        .items
        .iter()
        .filter(|i| i.choices.first().is_some_and(|ch| ch.id == SKATE))
        .collect();
    assert_eq!(skates.len(), 2);
    // The one with a known version keeps it; the other starts at Skip and names the other folder.
    let rows: Vec<(RecompImportLauncher, Option<&str>)> = skates
        .iter()
        .map(|i| (i.launcher, i.recomp_id.as_deref()))
        .collect();
    assert_eq!(
        rows,
        [
            (RecompImportLauncher::Quiver, Some(SKATE)),
            (RecompImportLauncher::Recomplauncher, None)
        ]
    );
    assert!(skates[1].notes[0].contains("Also installed with Quiver Launcher"));
}

#[tokio::test]
async fn a_multi_game_repository_picks_the_game_the_other_launcher_names_a_bare_folder_shows_its_match(
) {
    const MUA: &str = "github:x/mua#mua";
    const MUA2: &str = "github:x/mua#mua2";
    let cx = ctx().await;
    // One project for both games: the same name, the games differ.
    let mua = [
        RecompEntry {
            name: "MUA Port".to_string(),
            ..entry(MUA, "x/mua", "Marvel Ultimate Alliance")
        },
        RecompEntry {
            name: "MUA Port".to_string(),
            ..entry(MUA2, "x/mua", "Marvel Ultimate Alliance 2")
        },
    ];
    let mut cat = catalog();
    for e in &mua {
        cat.entries.insert(e.id.clone(), e.clone());
    }
    cat.by_repo.insert(
        "github:x/mua".to_string(),
        vec![MUA2.to_string(), MUA.to_string()],
    );
    let q = cx.tmp().join("Quiver Launcher");
    file(q.join("QuiverLauncher.exe"), "x").await;
    file(
        q.join("apps.json"),
        &json!({
            "apps": [
                {
                    "name": "Marvel Ultimate Alliance",
                    "folderName": "MarvelUltimateAlliance-MUAPort",
                    "repository": "x/mua"
                }
            ]
        })
        .to_string(),
    )
    .await;
    file(
        q.join("apps")
            .join("MarvelUltimateAlliance-MUAPort")
            .join("mua.exe"),
        "x",
    )
    .await;
    let zelda = rl_zelda(cx.tmp()).await;
    let h = setup(&cx.root, |d| d.catalog = Arc::new(cat));
    let scan = h.importer.scan(&[s(&q), s(&zelda)]).await.expect("scan");
    let row = scan
        .items
        .iter()
        .find(|i| i.launcher == RecompImportLauncher::Quiver)
        .expect("Quiver's row");
    assert_eq!(row.recomp_id.as_deref(), Some(MUA));
    assert_eq!(row.choices[0].id, MUA);
    // RecompLauncher's folder is only its app id: the row shows the recompilation it surely is.
    assert_eq!(
        scan.items
            .iter()
            .find(|i| i.folder == s(&zelda))
            .expect("Zelda's row")
            .name,
        "Zelda 64 Recompiled"
    );
}

#[tokio::test]
async fn the_catalog_list_says_which_recompilations_are_installed_already() {
    let cx = ctx().await;
    set_installed(
        &create_recomp_state(&cx.root),
        installed_stub(SKATE, cx.root.join("x"), "v1"),
    )
    .await;
    let zelda = rl_zelda(cx.tmp()).await;
    let h = setup(&cx.root, |_| {});
    let scan = h.importer.scan(&[s(&zelda)]).await.expect("scan");
    assert!(
        scan.catalog
            .iter()
            .find(|c| c.id == SKATE)
            .expect("Skate")
            .installed
    );
    let zelda_row = scan.catalog.iter().find(|c| c.id == ZELDA).expect("Zelda");
    assert!(!zelda_row.installed);
    assert!(!zelda_row.target_taken);
    assert_eq!(zelda_row.target, s(zelda_target(&cx.root)));
}
