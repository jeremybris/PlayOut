use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use chrono::DateTime;

use super::files::{real_inside, Backups, NowFn};
use crate::emulator_setup::junction::symlink_junction;

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-emusync-files-")
        .tempdir()
        .expect("temp dir")
}

/// Every file under `root`; none when it is missing.
fn list_all(root: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .collect()
}

/// A clock moved on by hand, from `start`.
fn clock(start: &str) -> (Arc<AtomicI64>, NowFn) {
    let start = DateTime::parse_from_rfc3339(start)
        .expect("a date")
        .timestamp_millis();
    let t = Arc::new(AtomicI64::new(start));
    let read = t.clone();
    (t, Arc::new(move || read.load(Ordering::SeqCst)))
}

#[tokio::test]
async fn copies_the_same_content_once_while_its_replace_keeps_failing_and_again_when_it_changed() {
    let tmp = temp();
    let dir = tmp.path();
    let file = dir.join("save.srm");
    std::fs::write(&file, "v1").unwrap();
    let (t, now) = clock("2026-11-12T12:00:00Z");
    let backups = Backups::new(dir.join("backups"), Some(now));
    let copy = |hash: &'static str| backups.copy(&file, "saves/save.srm", hash);
    assert!(copy("h1").await.unwrap().is_some());
    t.fetch_add(5 * 60_000, Ordering::SeqCst);
    assert!(copy("h1").await.unwrap().is_none());
    std::fs::write(&file, "v2").unwrap();
    assert!(copy("h2").await.unwrap().is_some());
    assert_eq!(list_all(&dir.join("backups")).len(), 2);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "v2");
}

#[tokio::test]
async fn moves_deleted_files_in_and_prunes_folders_older_than_30_days() {
    let tmp = temp();
    let dir = tmp.path();
    let (t, now) = clock("2026-10-01T00:00:00Z");
    let backups = Backups::new(dir.join("backups"), Some(now));
    let file = dir.join("gone.srm");
    std::fs::write(&file, "x").unwrap();
    backups.keep(&file, "saves/gone.srm").await.unwrap();
    assert!(!file.exists());
    assert_eq!(list_all(&dir.join("backups")).len(), 1);
    t.fetch_add(31 * 86_400_000, Ordering::SeqCst);
    backups.prune().await;
    assert_eq!(list_all(&dir.join("backups")).len(), 0);
}

#[tokio::test]
async fn is_false_through_a_junction_anywhere_on_the_way_true_for_plain_and_new_paths() {
    let tmp = temp();
    let dir = tmp.path();
    let root = dir.join("Emulation");
    std::fs::create_dir_all(root.join("saves").join("real")).unwrap();
    std::fs::create_dir(dir.join("outside")).unwrap();
    symlink_junction(&dir.join("outside"), &root.join("saves").join("link"))
        .await
        .unwrap();
    assert!(real_inside(&root, "saves/real/a.srm").await);
    assert!(real_inside(&root, "saves/new/deeper/a.srm").await);
    assert!(!real_inside(&root, "saves/link/a.srm").await);
    assert!(!real_inside(&root, "saves/link").await);
    assert!(!real_inside(dir.join("missing"), "saves/a.srm").await);
}
