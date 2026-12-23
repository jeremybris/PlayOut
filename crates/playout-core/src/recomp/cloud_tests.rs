// Port of src/main/recomp/cloud.test.ts.
//
// PORT-NOTE: the TS tests spied on `fs.rename` / `fs.copyFile`; here they go through cloud.rs' own seam
// (`cloud::testing::set_hook`, a hook of the test's thread). Those that spied on `fs.readdir` / `fs.lstat` steer
// saves.rs' listing through its seams (`saves::LISTED_AS_LINKS`, `saves::UNREADABLE`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, TimeZone, Utc};
use parking_lot::Mutex;
use playout_shared::recomp::{
    RecompCloudConflict, RecompCloudState, OLD_RECOMP_CLOUD_FOLDER, RECOMP_SAVES_FOLDER,
};
use tempfile::TempDir;
use tokio::sync::{Notify, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::i18n::set_main_language;
use crate::logger::Logger;
use crate::streaming::emulation_sync::rules::{is_excluded, SyncScope};
use crate::util::fs::io_error_from_code;
use crate::util::zip::{list_zip, read_zip_entry, ZipOptions};

use super::cloud::testing::{set_hook, Fault, FsCall, HookGuard};
use super::cloud::SyncDirection::{AfterPlay, BeforePlay, Manual};
use super::cloud::{
    adopt_old_copy, cloud_save_key, is_writable_save_root, old_cloud_save_dir, read_copy_meta,
    resolve_conflict, sync_saves, write_zip, CloudSyncDeps, FreshChangedError, SaveConflictAnswer,
    SyncDirection, WriteZipEntry, ZipSource,
};
use super::saves::{hash_saves, LISTED_AS_LINKS, UNREADABLE};

const ID: &str = "github:Mr-Wiseguy/Zelda64Recomp#mm";
const FOLDER: &str = "Zelda 64 Recompiled (mr-wiseguy-zelda64recomp-mm)";

/// The tests read the English messages; the one that switches the language holds this for writing meanwhile.
static LANGUAGE: RwLock<()> = RwLock::const_new(());

struct Fixture {
    /// Removes the folder when the test ends (the TS `afterEach`).
    _tmp: TempDir,
    tmp: PathBuf,
    /// The Emulation folder.
    emu_dir: PathBuf,
    saves: PathBuf,
    other_saves: PathBuf,
    _english: Option<RwLockReadGuard<'static, ()>>,
}

fn make_fixture(english: Option<RwLockReadGuard<'static, ()>>) -> Fixture {
    let holder = tempfile::Builder::new()
        .prefix("playout-cloud-")
        .tempdir()
        .expect("a temp folder");
    let tmp = holder.path().to_path_buf();
    let emu_dir = tmp.join("Emulation");
    std::fs::create_dir(&emu_dir).expect("the Emulation folder");
    Fixture {
        saves: tmp.join("A").join("Zelda64Recompiled").join("saves"),
        other_saves: tmp.join("B").join("Zelda64Recompiled").join("saves"),
        _tmp: holder,
        tmp,
        emu_dir,
        _english: english,
    }
}

async fn fixture() -> Fixture {
    make_fixture(Some(LANGUAGE.read().await))
}

/// A fixture for the test that changes the language (no other test of this file reads messages meanwhile).
async fn fixture_translating() -> (Fixture, RwLockWriteGuard<'static, ()>) {
    let guard = LANGUAGE.write().await;
    (make_fixture(None), guard)
}

impl Fixture {
    fn base(&self) -> PathBuf {
        self.emu_dir.join(RECOMP_SAVES_FOLDER).join(FOLDER)
    }

    /// Where replaced Emulation-folder copies are backed up on a PC (never in the Emulation folder).
    fn copy_backups(&self, machine: &str) -> PathBuf {
        self.backups(machine).join("replaced copies")
    }

    /// A PC's backups of this recompilation.
    fn backups(&self, machine: &str) -> PathBuf {
        self.tmp
            .join(format!("backups-{machine}"))
            .join(cloud_save_key(ID))
    }

    fn deps(&self, machine: &str) -> CloudSyncDeps {
        CloudSyncDeps {
            root_dir: self.emu_dir.clone(),
            dir: self.base(),
            machine: machine.to_string(),
            machine_id: None,
            log: Logger::silent(),
            backups_dir: self.tmp.join(format!("backups-{machine}")),
            now: Some(Arc::new(|| at(0))),
            templates: Some(vec!["{local}/Zelda64Recompiled/saves".to_string()]),
            log_tag: None,
            extra_meta: None,
            roots_by_position: None,
        }
    }

    fn deps_with(&self, machine: &str, over: impl FnOnce(&mut CloudSyncDeps)) -> CloudSyncDeps {
        let mut deps = self.deps(machine);
        over(&mut deps);
        deps
    }

    /// Deps for an Emulation folder that is not there (a disconnected drive).
    fn gone(&self, machine: &str) -> CloudSyncDeps {
        self.deps_with(machine, |d| {
            d.root_dir = self.tmp.join("gone");
            d.dir = self.tmp.join("gone").join(RECOMP_SAVES_FOLDER).join(FOLDER);
        })
    }
}

/// 2026-11-14T10:<minute>:00Z.
fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 14, 10, minute, 0)
        .single()
        .expect("a date")
}

fn state() -> RecompCloudState {
    RecompCloudState {
        enabled: true,
        synced_hash: None,
        local_hash: None,
        synced_at: None,
        pending: false,
        error: None,
        conflict: None,
        fresh_start: None,
    }
}

fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

fn write(p: impl AsRef<Path>, content: &str) {
    let p = p.as_ref();
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).expect("the file's folder");
    }
    std::fs::write(p, content).expect("the file");
}

fn read(p: impl AsRef<Path>) -> Option<String> {
    std::fs::read_to_string(p).ok()
}

fn exists(p: impl AsRef<Path>) -> bool {
    std::fs::metadata(p).is_ok()
}

fn names_in(dir: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn zips(dir: impl AsRef<Path>) -> Vec<String> {
    names_in(dir)
        .into_iter()
        .filter(|n| n.ends_with(".zip"))
        .collect()
}

/// `fs.cp(from, to, { recursive: true })`.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("the folder");
    for entry in std::fs::read_dir(from)
        .expect("the folder's entries")
        .flatten()
    {
        let target = to.join(entry.file_name());
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("the file's copy");
        }
    }
}

fn set_read_only(path: &Path, read_only: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if read_only { 0o444 } else { 0o666 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
    }
    #[cfg(not(unix))]
    {
        let mut permissions = std::fs::metadata(path).expect("the file").permissions();
        permissions.set_readonly(read_only);
        std::fs::set_permissions(path, permissions).expect("chmod");
    }
}

fn is_read_only(path: &Path) -> bool {
    let st = std::fs::metadata(path).expect("the file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        st.permissions().mode() & 0o200 == 0
    }
    #[cfg(not(unix))]
    {
        st.permissions().readonly()
    }
}

async fn sync(
    paths: &[&Path],
    s: &RecompCloudState,
    deps: &CloudSyncDeps,
    direction: SyncDirection,
) -> RecompCloudState {
    let paths: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    sync_saves(ID, &paths, s, deps, direction).await
}

async fn resolve(
    paths: &[&Path],
    s: &RecompCloudState,
    keep: SaveConflictAnswer,
    deps: &CloudSyncDeps,
) -> Result<RecompCloudState, FreshChangedError> {
    let paths: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    resolve_conflict(ID, &paths, s, keep, deps).await
}

async fn hash_of(paths: &[&Path]) -> Option<String> {
    let paths: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    hash_saves(&paths).await.expect("the saves' hash").hash
}

async fn zip_names(zip: &Path) -> Vec<String> {
    list_zip(zip)
        .await
        .expect("the zip's entries")
        .into_iter()
        .map(|e| e.name)
        .collect()
}

async fn zip_text(zip: &Path, name: &str) -> String {
    let entries = list_zip(zip).await.expect("the zip's entries");
    let entry = entries
        .iter()
        .find(|e| e.name == name)
        .expect("the entry in the zip");
    let bytes = read_zip_entry(zip, entry, ZipOptions::default())
        .await
        .expect("the entry's content");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `{ pending: false, error: null }`.
fn assert_done(s: &RecompCloudState) {
    assert!(!s.pending, "pending: {:?}", s.error);
    assert_eq!(s.error, None);
}

/// `{ pending: false, error: null, conflict: null }`.
fn assert_settled(s: &RecompCloudState) {
    assert_done(s);
    assert_eq!(s.conflict, None);
}

fn error_of(s: &RecompCloudState) -> &str {
    s.error.as_deref().unwrap_or("")
}

// ---- layout ----

#[tokio::test]
async fn layout_makes_a_filesystem_safe_key_per_recompilation() {
    let fx = fixture().await;
    assert_eq!(cloud_save_key(ID), "github-mr-wiseguy-zelda64recomp-mm");
    assert_eq!(cloud_save_key("gitlab:a/b/c"), "gitlab-a-b-c");
    assert_eq!(cloud_save_key(":::"), "recomp");
    assert_eq!(
        old_cloud_save_dir(fx.tmp.join("Drive"), ID),
        fx.tmp
            .join("Drive")
            .join(OLD_RECOMP_CLOUD_FOLDER)
            .join("github-mr-wiseguy-zelda64recomp-mm")
    );
}

#[tokio::test]
async fn layout_never_treats_a_broad_folder_as_a_save_root() {
    let fx = fixture().await;
    assert!(!is_writable_save_root("C:\\"));
    assert!(!is_writable_save_root("relative"));
    assert!(is_writable_save_root(fx.tmp.join("x")));
    let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users".to_string());
    assert!(!is_writable_save_root(profile));
}

// ---- writeZip ----

#[tokio::test]
async fn write_zip_writes_a_zip_util_zip_can_read() {
    let fx = fixture().await;
    write(fx.tmp.join("f.sav"), "hello hello hello hello hello");
    let dest = fx.tmp.join("out").join("b.zip");
    write_zip(
        &dest,
        &[
            WriteZipEntry {
                name: "meta.json".to_string(),
                from: ZipSource::Data(b"{\"a\":1}".to_vec()),
            },
            WriteZipEntry {
                name: "0/dir/f.sav".to_string(),
                from: ZipSource::File(fx.tmp.join("f.sav")),
            },
        ],
    )
    .await
    .expect("the zip");
    assert_eq!(zip_names(&dest).await, vec!["meta.json", "0/dir/f.sav"]);
    assert_eq!(
        zip_text(&dest, "0/dir/f.sav").await,
        "hello hello hello hello hello"
    );
    assert_eq!(zip_text(&dest, "meta.json").await, "{\"a\":1}");
    assert_eq!(names_in(fx.tmp.join("out")), vec!["b.zip"]);
}

// ---- syncSaves ----

#[tokio::test]
async fn sync_saves_does_nothing_while_copying_the_saves_is_off() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s = RecompCloudState {
        enabled: false,
        ..state()
    };
    assert_eq!(
        sync(&[&fx.saves], &s, &fx.deps("PC-A"), BeforePlay).await,
        s
    );
    assert!(!exists(fx.base()));
}

#[tokio::test]
async fn sync_saves_copies_to_the_emulation_folder_when_it_has_no_copy_then_is_in_sync() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    write(fx.saves.join("sub").join("b.sav"), "B1");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let local = hash_of(&[&fx.saves]).await;
    assert!(local.is_some());
    assert_eq!(s1.synced_hash, local);
    assert_eq!(s1.local_hash, local);
    assert_settled(&s1);
    let base = fx.base();
    assert_eq!(
        read(base.join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    assert_eq!(
        read(base.join("current").join("0").join("sub").join("b.sav")).as_deref(),
        Some("B1")
    );
    let meta = read_copy_meta(&base).await.expect("the copy's meta.json");
    assert_eq!(Some(meta.hash.clone()), local);
    assert_eq!(meta.at, "2026-11-14T10:00:00.000Z");
    assert_eq!(meta.machine, "PC-A");
    assert_eq!(meta.machine_id, None);
    assert_eq!(meta.roots, vec!["{local}/Zelda64Recompiled/saves"]);
    assert_eq!(meta.history, Some(Vec::new()));
    assert_eq!(meta.extra, None);
    // No temp folders left behind.
    assert_eq!(names_in(&base), vec!["current", "meta.json"]);
    // Second run: in sync, nothing changes.
    let s2 = sync(&[&fx.saves], &s1, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(s2.synced_hash, local);
    assert_done(&s2);
}

#[tokio::test]
async fn sync_saves_restores_onto_a_pc_with_no_saves() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    assert_eq!(read(fx.other_saves.join("a.sav")).as_deref(), Some("A1"));
    assert_eq!(s.synced_hash, hash_of(&[&fx.saves]).await);
}

#[tokio::test]
async fn sync_saves_copy_newer_backs_up_this_pc_then_copies_back() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    // PC-B plays: changes a, adds b, removes nothing; uploads.
    write(fx.other_saves.join("a.sav"), "A2");
    write(fx.other_saves.join("b.sav"), "B2");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    // PC-A has an extra local file the cloud never had, plus a sibling outside the root.
    let sibling = fx
        .saves
        .parent()
        .expect("the saves' parent")
        .join("config.ini");
    write(&sibling, "keep me");
    let s = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), BeforePlay).await;
    // PC-A's saves were unchanged since its last sync → cloud newer.
    assert_eq!(s.conflict, None);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A2"));
    assert_eq!(read(fx.saves.join("b.sav")).as_deref(), Some("B2"));
    assert_eq!(read(&sibling).as_deref(), Some("keep me"));
    let backups = zips(fx.backups("PC-A"));
    assert_eq!(backups.len(), 1);
    let zip_path = fx.backups("PC-A").join(&backups[0]);
    assert_eq!(
        zip_names(&zip_path).await,
        vec!["playout-saves.json", "0/a.sav"]
    );
}

#[tokio::test]
async fn sync_saves_removes_a_local_save_the_newer_cloud_copy_deleted() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    write(fx.saves.join("old.sav"), "old");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    std::fs::remove_file(fx.other_saves.join("old.sav")).unwrap();
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), BeforePlay).await;
    assert!(!exists(fx.saves.join("old.sav")));
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A1"));
}

#[tokio::test]
async fn sync_saves_local_newer_backs_up_the_copy_on_this_pc_then_copies() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A2");
    let s2 = sync(&[&fx.saves], &s1, &fx.deps("PC-A"), AfterPlay).await;
    assert_eq!(s2.synced_hash, hash_of(&[&fx.saves]).await);
    let base = fx.base();
    assert_eq!(
        read(base.join("current").join("0").join("a.sav")).as_deref(),
        Some("A2")
    );
    assert!(!exists(base.join("backups")));
    let backups = zips(fx.copy_backups("PC-A"));
    assert_eq!(backups, vec!["2026-11-14T10-00-00Z PC-A.zip"]);
    let zip_path = fx.copy_backups("PC-A").join(&backups[0]);
    assert_eq!(zip_text(&zip_path, "0/a.sav").await, "A1");
}

#[tokio::test]
async fn sync_saves_keeps_the_newest_10_backups_of_replaced_copies() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "v0");
    let mut s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    for i in 1..=12u32 {
        write(fx.saves.join("a.sav"), &format!("v{i}"));
        let deps = fx.deps_with("PC-A", |d| d.now = Some(Arc::new(move || at(i))));
        s = sync(&[&fx.saves], &s, &deps, AfterPlay).await;
    }
    assert_eq!(zips(fx.copy_backups("PC-A")).len(), 10);
}

#[tokio::test]
async fn sync_saves_both_changed_a_conflict_nothing_overwritten() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "B-played");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A-played");
    let s = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), AfterPlay).await;
    let conflict = s.conflict.as_ref().expect("a conflict");
    assert_eq!(conflict.cloud_device, "PC-B");
    assert_eq!(conflict.cloud_at, "2026-11-14T10:00:00.000Z");
    assert_eq!(s.synced_hash, s_a.synced_hash);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A-played"));
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("B-played")
    );
    // Still a conflict on the next try.
    assert!(sync(&[&fx.saves], &s, &fx.deps("PC-A"), BeforePlay)
        .await
        .conflict
        .is_some());
}

#[tokio::test]
async fn sync_saves_a_copy_several_uploads_ahead_of_this_pc_is_still_taken() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let mut s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    for v in ["B2", "B3", "B4"] {
        write(fx.other_saves.join("a.sav"), v);
        s_b = sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    }
    let history = read_copy_meta(fx.base()).await.and_then(|m| m.history);
    assert_eq!(history.map(|h| h.len()), Some(3));
    let s = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(s.conflict, None);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("B4"));
}

#[tokio::test]
async fn sync_saves_two_pcs_played_offline_from_the_same_saves_the_merged_copy_is_a_conflict() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    // Offline: PC-B has its own copy of the Emulation folder.
    let emu_b = fx.tmp.join("EmulationB");
    copy_tree(&fx.emu_dir, &emu_b);
    let dir_b = emu_b.join(RECOMP_SAVES_FOLDER).join(FOLDER);
    let on_b = fx.deps_with("PC-B", |d| {
        d.root_dir = emu_b.clone();
        d.dir = dir_b.clone();
    });
    write(fx.saves.join("a.sav"), "A-offline");
    let s_a2 = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), AfterPlay).await;
    write(fx.other_saves.join("a.sav"), "B-offline");
    sync(&[&fx.other_saves], &s_b, &on_b, AfterPlay).await;
    // Reconnected: the Emulation folder sync kept PC-B's copy (newer files win).
    std::fs::remove_dir_all(fx.base()).unwrap();
    copy_tree(&dir_b, &fx.base());
    // PC-A's saves did not change since its own upload, but the copy did not come from it.
    let s = sync(&[&fx.saves], &s_a2, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(
        s.conflict.as_ref().map(|c| c.cloud_device.as_str()),
        Some("PC-B")
    );
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A-offline"));
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("B-offline")
    );
}

#[tokio::test]
async fn sync_saves_a_copy_from_an_older_version_no_history_newer_than_the_last_sync_is_still_taken(
) {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "B2");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    let meta_path = fx.base().join("meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_str(&read(&meta_path).expect("meta.json")).expect("its JSON");
    meta.as_object_mut().expect("an object").remove("history");
    std::fs::write(&meta_path, meta.to_string()).unwrap();
    let s = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(s.conflict, None);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("B2"));
}

#[tokio::test]
async fn sync_saves_never_synced_and_both_sides_differ_a_conflict() {
    let fx = fixture().await;
    write(fx.other_saves.join("a.sav"), "B");
    sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), BeforePlay).await;
    assert!(s.conflict.is_some());
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A"));
}

#[tokio::test]
async fn sync_saves_emulation_folder_missing_pending_with_an_error_nothing_touched() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s = sync(&[&fx.saves], &state(), &fx.gone("PC-A"), BeforePlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("cannot be reached"), "{:?}", s.error);
    assert!(!exists(fx.tmp.join("gone")));
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A1"));
}

#[tokio::test]
async fn sync_saves_a_copy_still_arriving_meta_ahead_of_the_files_is_left_alone() {
    let fx = fixture().await;
    write(fx.other_saves.join("a.sav"), "B");
    sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), AfterPlay).await;
    write(fx.base().join("current").join("0").join("a.sav"), "half");
    write(fx.saves.join("a.sav"), "A");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), BeforePlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("still arriving"), "{:?}", s.error);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A"));
}

#[tokio::test]
async fn sync_saves_repairs_this_pcs_own_interrupted_upload() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.base().join("current").join("0").join("a.sav"), "broken");
    let s2 = sync(&[&fx.saves], &s1, &fx.deps("PC-A"), BeforePlay).await;
    assert_done(&s2);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A")
    );
}

#[tokio::test]
async fn sync_saves_no_known_save_folders_an_explanation_no_change() {
    let fx = fixture().await;
    let s = sync(&[], &state(), &fx.deps("PC-A"), Manual).await;
    assert!(error_of(&s).contains("does not know"), "{:?}", s.error);
    assert!(!exists(fx.base()));
}

#[tokio::test]
async fn sync_saves_refuses_a_broad_save_root() {
    let fx = fixture().await;
    let s = sync(&[Path::new("C:\\")], &state(), &fx.deps("PC-A"), Manual).await;
    assert!(s.pending);
    assert!(
        error_of(&s).contains("not a folder PlayOut syncs"),
        "{:?}",
        s.error
    );
}

#[tokio::test]
async fn sync_saves_refuses_to_restore_across_a_different_number_of_save_folders() {
    let fx = fixture().await;
    write(fx.other_saves.join("a.sav"), "B");
    sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), AfterPlay).await;
    let two = [fx.tmp.join("C").join("one"), fx.tmp.join("C").join("two")];
    let s = sync(&[&two[0], &two[1]], &state(), &fx.deps("PC-A"), BeforePlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("save folder"), "{:?}", s.error);
    assert!(!exists(fx.tmp.join("C")));
}

#[tokio::test]
async fn sync_saves_syncs_a_single_file_save_root() {
    let fx = fixture().await;
    let file_a = fx.tmp.join("A").join("game.sav");
    let file_b = fx.tmp.join("B").join("game.sav");
    write(&file_a, "one");
    sync(&[&file_a], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s = sync(&[&file_b], &state(), &fx.deps("PC-B"), BeforePlay).await;
    assert_eq!(s.error, None);
    assert_eq!(read(&file_b).as_deref(), Some("one"));
}

// ---- resolveConflict ----

async fn conflict(fx: &Fixture) -> RecompCloudState {
    write(fx.saves.join("a.sav"), "A1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "B-played");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A-played");
    let s = sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), AfterPlay).await;
    assert!(s.conflict.is_some());
    s
}

#[tokio::test]
async fn resolve_conflict_keep_local_the_cloud_copy_is_backed_up_and_replaced() {
    let fx = fixture().await;
    let c = conflict(&fx).await;
    let s = resolve(
        &[&fx.saves],
        &c,
        SaveConflictAnswer::Local,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert_settled(&s);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A-played")
    );
    // PC-B backed up PC-A's first copy on PC-B; PC-A backs up PC-B's copy it replaces now.
    assert_eq!(zips(fx.copy_backups("PC-B")).len(), 1);
    assert_eq!(zips(fx.copy_backups("PC-A")).len(), 1);
    assert_eq!(
        read_copy_meta(fx.base())
            .await
            .map(|m| m.machine)
            .as_deref(),
        Some("PC-A")
    );
}

#[tokio::test]
async fn resolve_conflict_keep_the_copy_this_pc_is_backed_up_and_the_copy_put_back() {
    let fx = fixture().await;
    let c = conflict(&fx).await;
    let s = resolve(
        &[&fx.saves],
        &c,
        SaveConflictAnswer::Cloud,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert_settled(&s);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("B-played"));
    assert_eq!(zips(fx.backups("PC-A")).len(), 1);
}

#[tokio::test]
async fn resolve_conflict_emulation_folder_offline_pending_conflict_kept() {
    let fx = fixture().await;
    let c = conflict(&fx).await;
    let s = resolve(
        &[&fx.saves],
        &c,
        SaveConflictAnswer::Cloud,
        &fx.gone("PC-A"),
    )
    .await
    .unwrap();
    assert!(s.pending);
    assert_eq!(s.conflict, c.conflict);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A-played"));
}

// ---- copy safety ----

#[tokio::test]
async fn copy_safety_files_in_current_without_a_meta_json_are_a_copy_still_arriving_never_an_empty_copy(
) {
    let fx = fixture().await;
    write(
        fx.base().join("current").join("0").join("a.sav"),
        "from PC-B",
    );
    write(fx.saves.join("a.sav"), "A");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("still arriving"), "{:?}", s.error);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("from PC-B")
    );
    assert!(!exists(fx.base().join("meta.json")));
}

#[tokio::test]
async fn copy_safety_an_unreadable_meta_json_is_not_an_empty_copy_either() {
    let fx = fixture().await;
    write(fx.other_saves.join("a.sav"), "B");
    sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), AfterPlay).await;
    std::fs::write(fx.base().join("meta.json"), "{\"hash\": \"abc\", \"roo").unwrap();
    write(fx.saves.join("a.sav"), "A");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("still arriving"), "{:?}", s.error);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("B")
    );
}

#[tokio::test]
async fn copy_safety_keep_local_over_a_copy_without_meta_json_backs_that_copy_up_first() {
    let fx = fixture().await;
    write(fx.base().join("current").join("0").join("a.sav"), "orphan");
    write(fx.saves.join("a.sav"), "A");
    let s = resolve(
        &[&fx.saves],
        &state(),
        SaveConflictAnswer::Local,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert_eq!(s.error, None);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A")
    );
    let backups = zips(fx.copy_backups("PC-A"));
    assert_eq!(backups, vec!["2026-11-14T10-00-00Z unknown PC.zip"]);
    let zip_path = fx.copy_backups("PC-A").join(&backups[0]);
    assert_eq!(zip_text(&zip_path, "0/a.sav").await, "orphan");
}

#[tokio::test]
async fn copy_safety_a_swap_that_fails_puts_the_previous_copy_back() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A2");
    let s2 = {
        let _spy = set_hook(|call, from, to| {
            (call == FsCall::Rename
                && text(from).ends_with(".playout-new")
                && text(to).ends_with("current"))
            .then(|| Fault::Fail(io_error_from_code("EBUSY")))
        });
        sync(&[&fx.saves], &s1, &fx.deps("PC-A"), AfterPlay).await
    };
    assert!(s2.pending);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    let currents: Vec<String> = names_in(fx.base())
        .into_iter()
        .filter(|n| n.starts_with("current"))
        .collect();
    assert_eq!(currents, vec!["current"]);
    // Not stuck: the next try uploads.
    let s3 = sync(&[&fx.saves], &s2, &fx.deps("PC-A"), AfterPlay).await;
    assert_done(&s3);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A2")
    );
}

#[tokio::test]
async fn copy_safety_a_meta_json_that_cannot_be_written_takes_the_new_copy_out_again() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let before = read(fx.base().join("meta.json"));
    write(fx.saves.join("a.sav"), "A2");
    let s2 = {
        let _spy = set_hook(|call, _from, to| {
            (call == FsCall::Rename && text(to).ends_with("meta.json"))
                .then(|| Fault::Fail(std::io::Error::other("nope")))
        });
        sync(&[&fx.saves], &s1, &fx.deps("PC-A"), AfterPlay).await
    };
    assert!(s2.pending);
    assert_eq!(read(fx.base().join("meta.json")), before);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    let s3 = sync(&[&fx.saves], &s2, &fx.deps("PC-A"), AfterPlay).await;
    assert_done(&s3);
}

#[tokio::test]
async fn copy_safety_copies_each_saved_folder_back_into_the_local_folder_with_the_same_template_whatever_the_order(
) {
    let fx = fixture().await;
    let a = [
        fx.tmp.join("A").join("local"),
        fx.tmp.join("A").join("docs"),
    ];
    let b = [
        fx.tmp.join("B").join("docs"),
        fx.tmp.join("B").join("local"),
    ];
    let t_a = vec![
        "{local}/Foo/saves".to_string(),
        "{documents}/Foo".to_string(),
    ];
    let t_b = vec![
        "{documents}/Foo".to_string(),
        "{local}/Foo/saves".to_string(),
    ];
    write(a[0].join("l.sav"), "local save");
    write(a[1].join("d.sav"), "docs save");
    let deps_a = fx.deps_with("PC-A", |d| d.templates = Some(t_a.clone()));
    sync(&[&a[0], &a[1]], &state(), &deps_a, AfterPlay).await;
    write(b[0].join("stray.sav"), "B docs");
    let deps_b = fx.deps_with("PC-B", |d| d.templates = Some(t_b.clone()));
    let s_b = resolve(
        &[&b[0], &b[1]],
        &state(),
        SaveConflictAnswer::Cloud,
        &deps_b,
    )
    .await
    .unwrap();
    assert_eq!(s_b.error, None);
    assert_eq!(read(b[1].join("l.sav")).as_deref(), Some("local save"));
    assert_eq!(read(b[0].join("d.sav")).as_deref(), Some("docs save"));
    assert!(!exists(b[0].join("l.sav")));
    // In step afterwards: the same saves hash the same on both PCs.
    let again = sync(&[&b[0], &b[1]], &s_b, &deps_b, BeforePlay).await;
    assert_settled(&again);
    assert_eq!(again.synced_hash, s_b.synced_hash);
}

#[tokio::test]
async fn copy_safety_refuses_to_copy_back_into_save_folders_that_are_not_the_copys() {
    let fx = fixture().await;
    write(fx.other_saves.join("a.sav"), "B");
    let deps_b = fx.deps_with("PC-B", |d| {
        d.templates = Some(vec!["{documents}/Zelda".to_string()])
    });
    sync(&[&fx.other_saves], &state(), &deps_b, AfterPlay).await;
    let mine = fx.tmp.join("C").join("saves");
    let s = sync(&[&mine], &state(), &fx.deps("PC-A"), BeforePlay).await;
    assert!(s.pending);
    assert!(error_of(&s).contains("same save folders"), "{:?}", s.error);
    assert!(!exists(fx.tmp.join("C")));
}

#[test]
fn copy_safety_never_syncs_dot_folders_of_the_profile_the_start_menu_or_windows() {
    let profile = PathBuf::from(
        std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Ann".to_string()),
    );
    assert!(!is_writable_save_root(profile.join(".ssh")));
    assert!(!is_writable_save_root(
        profile
            .join("AppData")
            .join("Roaming")
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
    ));
    let windows =
        PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()));
    assert!(!is_writable_save_root(windows.join("Fonts")));
    // (Off Windows "C:\Users\Ann" is no absolute path, so nothing under it is a save root: the TS test ran on
    // Windows.)
    if cfg!(windows) {
        assert!(is_writable_save_root(
            profile
                .join("AppData")
                .join("Local")
                .join("Zelda64Recompiled")
        ));
    }
}

#[tokio::test]
async fn copy_safety_refuses_a_copy_folder_outside_the_emulation_folder() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let deps = fx.deps_with("PC-A", |d| d.dir = fx.tmp.join("elsewhere"));
    let s = sync(&[&fx.saves], &state(), &deps, AfterPlay).await;
    assert!(s.pending);
    assert!(
        error_of(&s).contains("not inside the Emulation folder"),
        "{:?}",
        s.error
    );
    assert!(!exists(fx.tmp.join("elsewhere")));
}

#[tokio::test]
async fn copy_safety_names_work_in_progress_so_the_emulation_folder_sync_leaves_it_out() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let s1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A2");
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let seen = seen.clone();
        let _spy = set_hook(move |call, from, to| {
            if call == FsCall::Rename {
                seen.lock().extend([text(from), text(to)]);
            }
            None
        });
        sync(&[&fx.saves], &s1, &fx.deps("PC-A"), AfterPlay).await;
    }
    let base = text(fx.base());
    let emu = text(&fx.emu_dir);
    let finished = |f: &str| {
        ["current", "meta.json"]
            .iter()
            .any(|name| f.ends_with(&format!("\\{name}")) || f.ends_with(&format!("/{name}")))
    };
    // Everything renamed in the copy folder except the finished current/ and meta.json is work in progress.
    let in_copy: Vec<String> = seen
        .lock()
        .iter()
        .filter(|f| f.starts_with(&base) && !finished(f))
        .map(|f| f[emu.len() + 1..].replace('\\', "/"))
        .collect();
    assert!(!in_copy.is_empty());
    let scope = SyncScope {
        extra_excluded: Vec::new(),
    };
    for rel in &in_copy {
        assert!(is_excluded(rel, &scope), "{rel}");
    }
    // The copy itself is synced.
    assert!(!is_excluded(
        &format!("{RECOMP_SAVES_FOLDER}/{FOLDER}/current/0/a.sav"),
        &scope
    ));
}

// ---- adoptOldCopy ----

/// An older PlayOut's copy in a cloud folder: written by the same sync, then moved there.
async fn old_copy(fx: &Fixture, content: &str) -> PathBuf {
    let drive = fx.tmp.join("Drive");
    let old = old_cloud_save_dir(&drive, ID);
    std::fs::create_dir_all(&drive).unwrap();
    write(fx.saves.join("a.sav"), content);
    let deps = fx.deps_with("PC-A", |d| {
        d.root_dir = drive.clone();
        d.dir = old.clone();
    });
    sync(&[&fx.saves], &state(), &deps, AfterPlay).await;
    std::fs::remove_dir_all(&fx.saves).unwrap();
    old
}

#[tokio::test]
async fn adopt_old_copy_copies_a_whole_old_copy_into_an_empty_emulation_folder_place_leaving_the_old_one_as_it_was(
) {
    let fx = fixture().await;
    let log = Logger::silent();
    let old = old_copy(&fx, "old cloud").await;
    let meta = read_copy_meta(&old).await;
    assert!(meta.is_some());
    assert!(adopt_old_copy(&old, fx.base(), &log).await);
    assert_eq!(read_copy_meta(fx.base()).await, meta);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("old cloud")
    );
    assert_eq!(
        read(old.join("current").join("0").join("a.sav")).as_deref(),
        Some("old cloud")
    );
    assert_eq!(names_in(fx.base()), vec!["current", "meta.json"]);
    // Never twice: the copy there now wins.
    assert!(!adopt_old_copy(&old, fx.base(), &log).await);
}

#[tokio::test]
async fn adopt_old_copy_then_follows_the_three_way_rule_with_no_last_synced_hash_different_saves_are_a_conflict(
) {
    let fx = fixture().await;
    let old = old_copy(&fx, "old cloud").await;
    adopt_old_copy(&old, fx.base(), &Logger::silent()).await;
    write(fx.saves.join("a.sav"), "newer here");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), BeforePlay).await;
    assert!(s.conflict.is_some());
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("newer here"));
}

#[tokio::test]
async fn adopt_old_copy_adopts_nothing_over_an_existing_copy_from_a_missing_folder_or_from_a_broken_copy(
) {
    let fx = fixture().await;
    let log = Logger::silent();
    let old = old_copy(&fx, "old cloud").await;
    write(
        fx.base().join("current").join("0").join("x.sav"),
        "here already",
    );
    assert!(!adopt_old_copy(&old, fx.base(), &log).await);
    assert!(!adopt_old_copy(fx.tmp.join("nowhere"), fx.emu_dir.join("other"), &log).await);
    write(
        old.join("current").join("0").join("a.sav"),
        "changed after meta",
    );
    assert!(!adopt_old_copy(&old, fx.emu_dir.join("third"), &log).await);
    assert!(!exists(fx.emu_dir.join("third")));
}

// ---- restore safety ----

/// Makes saves.rs' folder listings report the entries named `names` as links, the way Windows lists OneDrive
/// placeholders (cloud files, hydrated or not): every reparse point is a link to readdir, while lstat shows the regular
/// file or folder. (The TS limited it to one folder; the seam goes by name, and an entry of that name in the copy is
/// likewise told by lstat to be the file it is.)
fn as_placeholders(names: &[&str]) -> ListingSpy {
    LISTED_AS_LINKS.with(|listed| {
        *listed.borrow_mut() = names.iter().map(|name| name.to_string()).collect();
    });
    ListingSpy
}

/// Makes saves.rs fail to list the folder `path`, or to lstat the placeholder `path`, with the error `code`.
fn unreadable(path: &Path, code: &'static str) -> ListingSpy {
    UNREADABLE.with(|paths| *paths.borrow_mut() = vec![(path.to_path_buf(), code)]);
    ListingSpy
}

/// Takes saves.rs' listing seams out again when dropped (the TS `mockRestore`).
struct ListingSpy;

impl Drop for ListingSpy {
    fn drop(&mut self) {
        LISTED_AS_LINKS.with(|listed| listed.borrow_mut().clear());
        UNREADABLE.with(|paths| paths.borrow_mut().clear());
    }
}

#[tokio::test]
async fn restore_safety_a_save_that_is_a_onedrive_placeholder_is_a_save_never_restored_over_without_a_word(
) {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.other_saves.join("a.sav"), "B own");
    let s = {
        let _spy = as_placeholders(&["a.sav"]);
        sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await
    };
    assert!(s.conflict.is_some());
    assert_eq!(read(fx.other_saves.join("a.sav")).as_deref(), Some("B own"));
}

#[tokio::test]
async fn restore_safety_a_placeholder_folder_of_saves_is_walked_like_a_folder() {
    let fx = fixture().await;
    write(fx.saves.join("slots").join("a.sav"), "A1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let own = fx.other_saves.join("slots").join("a.sav");
    write(&own, "B own");
    let s = {
        let _spy = as_placeholders(&["slots"]);
        sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await
    };
    assert!(s.conflict.is_some());
    assert_eq!(read(&own).as_deref(), Some("B own"));
}

/// A link to a folder that needs no privilege: a junction on Windows (`fs.symlink(target, link, 'junction')`).
fn link_folder(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("mklink");
        assert!(made.status.success(), "mklink /J failed: {made:?}");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target, link).expect("the link");
    }
}

#[tokio::test]
async fn restore_safety_a_real_link_junction_inside_a_save_folder_is_still_not_followed() {
    let fx = fixture().await;
    let outside = fx.tmp.join("outside");
    write(outside.join("big.dat"), "not a save");
    write(fx.saves.join("a.sav"), "A1");
    link_folder(&outside, &fx.saves.join("linked"));
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    assert_eq!(s.error, None);
    assert!(!exists(fx.base().join("current").join("0").join("linked")));
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
}

#[tokio::test]
async fn restore_safety_a_placeholder_that_cannot_be_read_pending_nothing_restored_over_it() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let own = fx.other_saves.join("a.sav");
    write(&own, "B own");
    let s = {
        let _links = as_placeholders(&["a.sav"]);
        let _lstat = unreadable(&own, "EIO");
        sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await
    };
    assert!(s.pending);
    assert!(!error_of(&s).is_empty());
    assert_eq!(read(&own).as_deref(), Some("B own"));
}

#[tokio::test]
async fn restore_safety_a_save_folder_that_cannot_be_read_is_never_taken_for_an_empty_one_and_restored_over(
) {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    write(fx.saves.join("locked").join("x.sav"), "X1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let locked = fx.other_saves.join("locked");
    write(locked.join("x.sav"), "B own");
    let s = {
        let _spy = unreadable(&locked, "EACCES");
        sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await
    };
    assert!(s.pending);
    assert!(error_of(&s).contains(&text(&locked)), "{:?}", s.error);
    assert_eq!(read(locked.join("x.sav")).as_deref(), Some("B own"));
    assert!(!exists(fx.other_saves.join("a.sav")));
}

#[tokio::test]
async fn restore_safety_a_restore_that_fails_part_way_puts_this_pcs_saves_back_as_they_were() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    write(fx.saves.join("b.sav"), "B1");
    let s_a = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "A2");
    write(fx.other_saves.join("a0.sav"), "new");
    write(fx.other_saves.join("b.sav"), "B2");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    let from_copy = text(fx.base().join("current"));
    let s = {
        let _spy = set_hook(move |call, from, _to| {
            let from = text(from);
            (call == FsCall::CopyFile && from.starts_with(&from_copy) && from.ends_with("b.sav"))
                .then(|| Fault::Fail(io_error_from_code("EPERM")))
        });
        sync(&[&fx.saves], &s_a, &fx.deps("PC-A"), BeforePlay).await
    };
    assert!(s.pending);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A1"));
    assert_eq!(read(fx.saves.join("b.sav")).as_deref(), Some("B1"));
    assert!(!exists(fx.saves.join("a0.sav")));
    assert_eq!(hash_of(&[&fx.saves]).await, s_a.synced_hash);
    // The backup made before the restore is kept, and nothing else is left in the backups folder.
    let dir = fx.backups("PC-A");
    assert_eq!(zips(&dir).len(), 1);
    assert_eq!(names_in(&dir), zips(&dir));
    // Not stuck: the next try copies back.
    let again = sync(&[&fx.saves], &s, &fx.deps("PC-A"), BeforePlay).await;
    assert_settled(&again);
    assert_eq!(read(fx.saves.join("b.sav")).as_deref(), Some("B2"));
}

#[tokio::test]
async fn restore_safety_the_different_save_folders_refusal_is_translated() {
    let (fx, _language) = fixture_translating().await;
    write(fx.other_saves.join("a.sav"), "B");
    sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), AfterPlay).await;
    let two = [fx.tmp.join("C").join("one"), fx.tmp.join("C").join("two")];
    set_main_language("es");
    let s = sync(&[&two[0], &two[1]], &state(), &fx.deps("PC-A"), BeforePlay).await;
    set_main_language("en");
    assert!(s.pending);
    assert!(!error_of(&s).contains("same save folders"), "{:?}", s.error);
    assert!(
        error_of(&s).contains("{local}/Zelda64Recompiled/saves"),
        "{:?}",
        s.error
    );
}

// ---- interrupted copies, read-only saves and PCs sharing a name ----

/// A rename spy that fails (EBUSY) for the targets `fails` picks, until `off`.
struct BusyRenames {
    on: Arc<AtomicBool>,
    _spy: HookGuard,
}

impl BusyRenames {
    fn off(self) {
        self.on.store(false, Ordering::SeqCst);
    }
}

fn busy_renames(fails: impl Fn(&str) -> bool + Send + Sync + 'static) -> BusyRenames {
    let on = Arc::new(AtomicBool::new(true));
    let flag = on.clone();
    let spy = set_hook(move |call, _from, to| {
        (call == FsCall::Rename && flag.load(Ordering::SeqCst) && fails(&text(to)))
            .then(|| Fault::Fail(io_error_from_code("EBUSY")))
    });
    BusyRenames { on, _spy: spy }
}

fn leftovers(fx: &Fixture) -> Vec<String> {
    names_in(fx.base())
        .into_iter()
        .filter(|n| n.ends_with(".playout-new") || n.ends_with(".playout-old"))
        .collect()
}

#[tokio::test]
async fn interrupted_an_upload_cut_off_after_the_swap_is_finished_by_the_next_copy() {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let a1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let b1 = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    assert_eq!(read(fx.other_saves.join("a.sav")).as_deref(), Some("A1"));
    write(fx.saves.join("a.sav"), "A2");
    let busy = busy_renames(|to| to.ends_with("meta.json") || to.contains("current.failed"));
    let cut = sync(&[&fx.saves], &a1, &fx.deps("PC-A"), AfterPlay).await;
    busy.off();
    assert!(cut.error.as_deref().is_some_and(|e| !e.is_empty()));
    // current/ holds A2 while meta.json still names A1: every PC would read "still arriving" for good.
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A2")
    );
    assert_eq!(
        read_copy_meta(fx.base()).await.map(|m| m.hash),
        a1.synced_hash
    );
    // The faults are over: the next copy finishes the upload, and the other PC then takes A2.
    let again = sync(&[&fx.saves], &cut, &fx.deps("PC-A"), BeforePlay).await;
    assert_settled(&again);
    assert_eq!(
        read_copy_meta(fx.base()).await.map(|m| m.hash),
        hash_of(&[&fx.saves]).await
    );
    assert_eq!(leftovers(&fx), Vec::<String>::new());
    let b2 = sync(&[&fx.other_saves], &b1, &fx.deps("PC-B"), BeforePlay).await;
    assert_settled(&b2);
    assert_eq!(read(fx.other_saves.join("a.sav")).as_deref(), Some("A2"));
}

#[tokio::test]
async fn interrupted_an_upload_stopped_at_meta_json_is_finished_after_a_restart_also_with_new_saves_since(
) {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let a1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    write(fx.saves.join("a.sav"), "A2");
    {
        let reached = Arc::new(Notify::new());
        let at_meta = reached.clone();
        let _spy = set_hook(move |call, _from, to| {
            (call == FsCall::Rename && text(to).ends_with("meta.json")).then(|| {
                at_meta.notify_one();
                Fault::Hang // PlayOut stops here
            })
        });
        let deps = fx.deps("PC-A");
        let paths = [fx.saves.clone()];
        let stopped = sync_saves(ID, &paths, &a1, &deps, AfterPlay);
        tokio::pin!(stopped);
        tokio::select! {
            biased;
            _ = &mut stopped => panic!("the upload was to stop at meta.json"),
            _ = reached.notified() => {}
        }
    }
    // Restarted: the stored state is still A1's, and the player has changed the saves again since.
    write(fx.saves.join("a.sav"), "A3");
    let next = sync(&[&fx.saves], &a1, &fx.deps("PC-A"), Manual).await;
    assert_settled(&next);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A3")
    );
    assert_eq!(
        read_copy_meta(fx.base()).await.map(|m| m.hash),
        hash_of(&[&fx.saves]).await
    );
    assert_eq!(leftovers(&fx), Vec::<String>::new());
}

#[tokio::test]
async fn interrupted_an_unfinished_current_next_to_the_set_aside_copy_is_undone_and_backed_up_then_the_copy_goes_on(
) {
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    let a1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    // Left by an upload cut off before a pending meta.json was written (older versions wrote none).
    std::fs::rename(
        fx.base().join("current"),
        fx.base().join("current.0a1b2c3d.playout-old"),
    )
    .unwrap();
    write(fx.base().join("current").join("0").join("a.sav"), "HALF");
    write(fx.saves.join("a.sav"), "A2");
    let next = sync(&[&fx.saves], &a1, &fx.deps("PC-A"), AfterPlay).await;
    assert_settled(&next);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A2")
    );
    assert_eq!(leftovers(&fx), Vec::<String>::new());
    assert!(zips(fx.copy_backups("PC-A"))
        .iter()
        .any(|z| z.contains("unfinished copy")));
}

#[tokio::test]
async fn interrupted_another_pc_with_the_same_name_never_counts_as_this_one() {
    let fx = fixture().await;
    let pc_a = fx.deps_with("GAMING-PC", |d| {
        d.machine_id = Some("id-a".to_string());
        d.backups_dir = fx.tmp.join("backups-a");
    });
    let pc_b = fx.deps_with("GAMING-PC", |d| {
        d.machine_id = Some("id-b".to_string());
        d.backups_dir = fx.tmp.join("backups-b");
    });
    write(fx.saves.join("a.sav"), "A1");
    let a1 = sync(&[&fx.saves], &state(), &pc_a, AfterPlay).await;
    let b1 = sync(&[&fx.other_saves], &state(), &pc_b, BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "B2-NEWEST");
    sync(&[&fx.other_saves], &b1, &pc_b, AfterPlay).await;
    let b_meta = read_copy_meta(fx.base()).await.expect("PC-B's meta.json");
    assert_eq!(b_meta.machine_id.as_deref(), Some("id-b"));
    // On this side of the sync, the other PC's meta.json has arrived and its save not yet.
    write(fx.base().join("current").join("0").join("a.sav"), "A1");
    let a2 = sync(&[&fx.saves], &a1, &pc_a, Manual).await;
    assert!(a2.pending);
    assert!(error_of(&a2).contains("still arriving"), "{:?}", a2.error);
    assert_eq!(
        read_copy_meta(fx.base()).await.map(|m| m.hash),
        Some(b_meta.hash)
    );
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
}

#[tokio::test]
async fn interrupted_a_read_only_save_is_restored_over_and_stays_read_only_on_every_pc() {
    let fx = fixture().await;
    let (save_a, save_b) = (fx.saves.join("a.sav"), fx.other_saves.join("a.sav"));
    write(&save_a, "A1");
    set_read_only(&save_a, true);
    let a1 = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let b1 = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    assert_eq!(read(&save_b).as_deref(), Some("A1"));
    set_read_only(&save_a, false);
    write(&save_a, "A2");
    set_read_only(&save_a, true);
    let a2 = sync(&[&fx.saves], &a1, &fx.deps("PC-A"), AfterPlay).await;
    assert_done(&a2);
    let b2 = sync(&[&fx.other_saves], &b1, &fx.deps("PC-B"), BeforePlay).await;
    assert_settled(&b2);
    assert_eq!(read(&save_b).as_deref(), Some("A2"));
    assert!(is_read_only(&save_b));
    // Writable again, so the temp folder can be removed (the copy's file too).
    let copied = fx.base().join("current").join("0").join("a.sav");
    for f in [&save_a, &save_b, &copied] {
        if exists(f) {
            set_read_only(f, false);
        }
    }
}

// ---- saves gone from a PC that synced them before (asked first) ----

/// PC-A copied its saves, then they were deleted from PC-A.
async fn deleted_after_sync(fx: &Fixture) -> RecompCloudState {
    write(fx.saves.join("a.sav"), "A1");
    let s = sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    assert!(s.synced_hash.is_some());
    std::fs::remove_dir_all(&fx.saves).unwrap();
    s
}

fn gone_of(s: &RecompCloudState) -> Option<bool> {
    s.conflict.as_ref().and_then(|c| c.gone)
}

#[tokio::test]
async fn saves_gone_asks_instead_of_copying_back_and_touches_nothing() {
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let s = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(gone_of(&s), Some(true));
    assert_eq!(
        s.conflict.as_ref().map(|c| c.cloud_device.as_str()),
        Some("PC-A")
    );
    assert_eq!(s.local_hash, None);
    assert_done(&s);
    assert!(!exists(fx.saves.join("a.sav")));
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    // Asked again until answered.
    let again = sync(&[&fx.saves], &s, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(gone_of(&again), Some(true));
}

#[tokio::test]
async fn saves_gone_restore_from_the_emulation_folder_copies_them_back() {
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let asked = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    let s = resolve(
        &[&fx.saves],
        &asked,
        SaveConflictAnswer::Cloud,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert_settled(&s);
    assert_eq!(s.fresh_start, None);
    assert_eq!(read(fx.saves.join("a.sav")).as_deref(), Some("A1"));
    assert_eq!(s.synced_hash, hash_of(&[&fx.saves]).await);
}

#[tokio::test]
async fn saves_gone_start_fresh_the_game_starts_with_none_then_the_next_upload_replaces_the_copy() {
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let copied = s0.synced_hash.clone();
    let asked = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    let fresh = resolve(
        &[&fx.saves],
        &asked,
        SaveConflictAnswer::Fresh,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert_settled(&fresh);
    assert_eq!(fresh.fresh_start, Some(true));
    assert_eq!(fresh.synced_hash, copied);
    let in_copy = |name: &str| fx.base().join("current").join("0").join(name);
    // Nothing deleted: the copy stays as it was.
    assert_eq!(read(in_copy("a.sav")).as_deref(), Some("A1"));
    // The next start: no question, nothing copied back.
    let before = sync(&[&fx.saves], &fresh, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(before.conflict, None);
    assert_eq!(before.fresh_start, Some(true));
    assert!(!exists(fx.saves.join("a.sav")));
    // An after-play with still no saves keeps the copy.
    let empty = sync(&[&fx.saves], &before, &fx.deps("PC-A"), AfterPlay).await;
    assert_eq!(empty.conflict, None);
    assert_eq!(read(in_copy("a.sav")).as_deref(), Some("A1"));
    // The game made new saves: they are newer, the copy is backed up into "replaced copies" and replaced.
    write(fx.saves.join("new.sav"), "N1");
    let after = sync(&[&fx.saves], &empty, &fx.deps("PC-A"), AfterPlay).await;
    assert_settled(&after);
    assert_eq!(after.fresh_start, None);
    assert_eq!(after.synced_hash, hash_of(&[&fx.saves]).await);
    assert_eq!(read(in_copy("new.sav")).as_deref(), Some("N1"));
    assert!(!exists(in_copy("a.sav")));
    let backups = zips(fx.copy_backups("PC-A"));
    assert_eq!(backups.len(), 1);
    let zip_path = fx.copy_backups("PC-A").join(&backups[0]);
    assert_eq!(zip_text(&zip_path, "0/a.sav").await, "A1");
    assert_eq!(
        read_copy_meta(fx.base()).await.and_then(|m| m.history),
        Some(copied.into_iter().collect::<Vec<String>>())
    );
}

#[tokio::test]
async fn saves_gone_after_start_fresh_a_copy_another_pc_moved_on_asks_again() {
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let asked = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    let fresh = resolve(
        &[&fx.saves],
        &asked,
        SaveConflictAnswer::Fresh,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    let s_b = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    write(fx.other_saves.join("a.sav"), "B2");
    sync(&[&fx.other_saves], &s_b, &fx.deps("PC-B"), AfterPlay).await;
    let s = sync(&[&fx.saves], &fresh, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(gone_of(&s), Some(true));
    assert_eq!(
        s.conflict.as_ref().map(|c| c.cloud_device.as_str()),
        Some("PC-B")
    );
    assert!(!exists(fx.saves.join("a.sav")));
}

#[tokio::test]
async fn saves_gone_a_pc_that_never_synced_the_game_and_has_no_saves_still_takes_the_copy_silently()
{
    let fx = fixture().await;
    write(fx.saves.join("a.sav"), "A1");
    sync(&[&fx.saves], &state(), &fx.deps("PC-A"), AfterPlay).await;
    let s = sync(&[&fx.other_saves], &state(), &fx.deps("PC-B"), BeforePlay).await;
    assert_eq!(s.conflict, None);
    assert_eq!(read(fx.other_saves.join("a.sav")).as_deref(), Some("A1"));
}

#[tokio::test]
async fn saves_gone_unanswered_while_new_saves_appear_both_sides_are_asked_about_nothing_replaced()
{
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let asked = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    write(fx.saves.join("new.sav"), "N1");
    let s = sync(&[&fx.saves], &asked, &fx.deps("PC-A"), AfterPlay).await;
    assert!(s.conflict.is_some());
    assert_eq!(gone_of(&s), None);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    assert!(!exists(fx.base().join("current").join("0").join("new.sav")));
    assert_eq!(zips(fx.copy_backups("PC-A")).len(), 0);
}

#[tokio::test]
async fn saves_gone_start_fresh_pressed_after_the_saves_came_back_changes_nothing() {
    let fx = fixture().await;
    let s0 = deleted_after_sync(&fx).await;
    let asked = sync(&[&fx.saves], &s0, &fx.deps("PC-A"), BeforePlay).await;
    assert_eq!(gone_of(&asked), Some(true));
    // A stream made saves meanwhile; the player still sees (and answers) the older question.
    write(fx.saves.join("new.sav"), "N1");
    let refused = resolve(
        &[&fx.saves],
        &asked,
        SaveConflictAnswer::Fresh,
        &fx.deps("PC-A"),
    )
    .await;
    assert_eq!(refused, Err(FreshChangedError::new()));
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
    assert!(!exists(fx.base().join("current").join("0").join("new.sav")));
    // Not to a two-sided conflict either, and 'local' no longer means Start fresh with no saves here.
    let two_sided = RecompCloudState {
        conflict: asked
            .conflict
            .clone()
            .map(|c| RecompCloudConflict { gone: None, ..c }),
        ..asked.clone()
    };
    let refused = resolve(
        &[&fx.saves],
        &two_sided,
        SaveConflictAnswer::Fresh,
        &fx.deps("PC-A"),
    )
    .await;
    assert!(refused.is_err());
    std::fs::remove_file(fx.saves.join("new.sav")).unwrap();
    let no_local = resolve(
        &[&fx.saves],
        &asked,
        SaveConflictAnswer::Local,
        &fx.deps("PC-A"),
    )
    .await
    .unwrap();
    assert!(no_local.error.as_deref().is_some_and(|e| !e.is_empty()));
    assert_eq!(no_local.fresh_start, None);
    assert_eq!(
        read(fx.base().join("current").join("0").join("a.sav")).as_deref(),
        Some("A1")
    );
}
