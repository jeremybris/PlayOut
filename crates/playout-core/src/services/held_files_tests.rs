use std::path::{Path, PathBuf};

use async_trait::async_trait;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::held_files::{
    held_entry_valid, held_path_for, is_held_dir_name, move_aside, new_hold_id, put_back,
    trash_held, valid_hold_id, HeldEntry, HeldFileIo, HeldIo, MoveAsideResult, DEFAULT_HELD_IO,
    HELD_DIR,
};
use crate::util::fs::io_error_from_code;

const ID: &str = "m3x9k2-4f7a1c";

fn temp() -> TempDir {
    tempfile::Builder::new()
        .prefix("playout-held-")
        .tempdir()
        .unwrap()
}

fn exists(p: impl AsRef<Path>) -> bool {
    std::fs::metadata(p).is_ok()
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap()
}

fn text(p: impl AsRef<Path>) -> String {
    p.as_ref().to_string_lossy().into_owned()
}

fn entry(original: impl Into<String>, held: impl Into<String>) -> HeldEntry {
    HeldEntry {
        original: original.into(),
        held: held.into(),
    }
}

/// Given the number of the rename (from 1): the error it fails with, or None to do the real rename.
type RenameFailure = Box<dyn Fn(usize) -> Option<anyhow::Error> + Send + Sync>;

/// Real renames in the temp folder; a fake Recycle Bin that records and removes.
#[derive(Default)]
struct TestIo {
    /// Overrides `rename`: no retries, fails when this says so.
    rename_failure: Option<RenameFailure>,
    /// Overrides `trash`: always fails with this message.
    trash_failure: Option<&'static str>,
    /// The target of every rename asked for.
    renames: Mutex<Vec<String>>,
    trashed: Mutex<Vec<String>>,
}

#[async_trait]
impl HeldFileIo for TestIo {
    async fn rename(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let n = {
            let mut renames = self.renames.lock();
            renames.push(text(to));
            renames.len()
        };
        let Some(failure) = &self.rename_failure else {
            return DEFAULT_HELD_IO.rename(from, to).await;
        };
        if let Some(err) = failure(n) {
            return Err(err);
        }
        tokio::fs::rename(from, to).await?;
        Ok(())
    }
    async fn mkdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.mkdir(dir).await
    }
    async fn rmdir(&self, dir: &Path) -> anyhow::Result<()> {
        DEFAULT_HELD_IO.rmdir(dir).await
    }
    async fn exists(&self, path: &Path) -> bool {
        DEFAULT_HELD_IO.exists(path).await
    }
}

#[async_trait]
impl HeldIo for TestIo {
    async fn trash(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(failure) = self.trash_failure {
            anyhow::bail!(failure);
        }
        self.trashed.lock().push(text(path));
        if path.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }
}

fn io() -> TestIo {
    TestIo::default()
}

struct DiscSet {
    cue: String,
    bin: String,
    entries: Vec<HeldEntry>,
}

fn psx(tmp: &TempDir) -> PathBuf {
    tmp.path().join("roms").join("psx")
}

/// A .cue set in <tmp>/roms/psx: the data file first, the card's own file last (image_trash_order).
fn disc_set(tmp: &TempDir) -> DiscSet {
    let dir = psx(tmp);
    std::fs::create_dir_all(&dir).unwrap();
    let cue = text(dir.join("Game.cue"));
    let bin = text(dir.join("Game.bin"));
    std::fs::write(&cue, "cue").unwrap();
    std::fs::write(&bin, "bin").unwrap();
    let entries = [&bin, &cue]
        .into_iter()
        .map(|original| entry(original.clone(), held_path_for(original, ID)))
        .collect();
    DiscSet { cue, bin, entries }
}

// held-files: paths

#[test]
fn holds_a_file_in_a_hidden_folder_right_beside_it_never_anywhere_else() {
    let (original, folder) = if cfg!(windows) {
        ("C:\\roms\\ps2\\Game.iso", "C:\\roms\\ps2")
    } else {
        ("/roms/ps2/Game.iso", "/roms/ps2")
    };
    assert_eq!(
        held_path_for(original, ID),
        text(Path::new(folder).join(HELD_DIR).join(ID).join("Game.iso"))
    );
    assert!(is_held_dir_name(".playout-held"));
    assert!(is_held_dir_name(".PlayOut-Held"));
    assert!(!is_held_dir_name("held"));
}

#[test]
fn accepts_only_entries_playout_made_for_that_hold() {
    let tmp = temp();
    let original = text(tmp.path().join("Game.iso"));
    let valid =
        |original: &str, held: String, id: &str| held_entry_valid(&entry(original, held), id);
    assert!(valid(&original, held_path_for(&original, ID), ID));
    // Another hold's path, a path elsewhere, a relative original, a bad id.
    assert!(!valid(
        &original,
        held_path_for(&original, "other-123456"),
        ID
    ));
    assert!(!valid(
        &original,
        text(tmp.path().join("elsewhere").join("Game.iso")),
        ID
    ));
    assert!(!valid("Game.iso", held_path_for("Game.iso", ID), ID));
    assert!(!valid(&original, held_path_for(&original, "../x"), "../x"));
    // An original inside a holding folder (a hold of a hold) is refused too.
    let inside = text(tmp.path().join(HELD_DIR).join(ID).join("Game.iso"));
    assert!(!valid(&inside, held_path_for(&inside, ID), ID));
}

/// Not in the TypeScript tests: Node's basename and resolve on an original written with `..` or a trailing separator.
#[test]
fn names_a_folder_as_node_does_however_its_path_is_written() {
    let tmp = temp();
    let folder = text(tmp.path().join("Game"));
    let held = held_path_for(&folder, ID);
    let sep = std::path::MAIN_SEPARATOR;
    for original in [format!("{folder}{sep}"), format!("{folder}{sep}sub{sep}..")] {
        assert_eq!(held_path_for(&original, ID), held, "{original}");
        assert!(
            held_entry_valid(&entry(original.clone(), held.clone()), ID),
            "{original}"
        );
    }
    // A root has no name: never held.
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    assert!(!held_entry_valid(&entry(root, held_path_for(root, ID)), ID));
}

#[test]
fn makes_valid_hold_ids() {
    let id = new_hold_id(Some(1_700_000_000_000), Some(&|| 0.5));
    assert!(valid_hold_id(&id));
    assert!(!valid_hold_id("a/b"));
    assert!(!valid_hold_id(""));
}

// held-files: move aside, put back, Recycle Bin

#[tokio::test]
async fn moves_the_set_aside_and_puts_it_back_exactly_card_file_first_leaving_no_holding_folder() {
    let tmp = temp();
    let DiscSet { cue, bin, entries } = disc_set(&tmp);
    assert_eq!(move_aside(&entries, ID, &io()).await, MoveAsideResult::Ok);
    assert!(!exists(&cue));
    assert!(!exists(&bin));
    assert_eq!(read(held_path_for(&cue, ID)), "cue");
    let recording = io();
    let back = put_back(&entries, ID, &recording).await;
    assert!(back.ok);
    assert_eq!(back.message, "Restored");
    assert_eq!(back.left, vec![]);
    assert_eq!(*recording.renames.lock(), vec![cue.clone(), bin.clone()]);
    assert_eq!(read(&cue), "cue");
    assert_eq!(read(&bin), "bin");
    assert!(!exists(psx(&tmp).join(HELD_DIR)));
}

#[tokio::test]
async fn a_rename_that_fails_part_way_puts_back_what_moved_a_rename_across_drives_too() {
    let tmp = temp();
    let DiscSet { cue, bin, entries } = disc_set(&tmp);
    let failing = TestIo {
        rename_failure: Some(Box::new(|n| {
            (n == 2).then(|| io_error_from_code("EXDEV").into())
        })),
        ..io()
    };
    let r = move_aside(&entries, ID, &failing).await;
    assert_eq!(
        r,
        MoveAsideResult::Failed {
            message: "Game.cue could not be moved aside on its own drive".to_string(),
            stuck: vec![],
        }
    );
    assert_eq!(read(&cue), "cue");
    assert_eq!(read(&bin), "bin");
    assert!(!exists(psx(&tmp).join(HELD_DIR)));
}

#[tokio::test]
async fn reports_what_could_not_be_put_back_after_a_failure_still_held_never_lost() {
    let tmp = temp();
    let DiscSet { bin, entries, .. } = disc_set(&tmp);
    let failing = TestIo {
        rename_failure: Some(Box::new(|n| match n {
            2 => Some(anyhow::anyhow!("locked")),
            3 => Some(anyhow::anyhow!("locked too")),
            _ => None,
        })),
        ..io()
    };
    match move_aside(&entries, ID, &failing).await {
        MoveAsideResult::Failed { stuck, .. } => assert_eq!(stuck, vec![entries[0].clone()]),
        MoveAsideResult::Ok => panic!("the move should have failed"),
    }
    assert!(exists(held_path_for(&bin, ID)));
}

#[tokio::test]
async fn never_moves_over_something_already_held_at_that_path() {
    let tmp = temp();
    let DiscSet { bin, entries, .. } = disc_set(&tmp);
    std::fs::create_dir_all(psx(&tmp).join(HELD_DIR).join(ID)).unwrap();
    std::fs::write(held_path_for(&bin, ID), "other").unwrap();
    let r = move_aside(&entries, ID, &io()).await;
    assert!(!r.ok());
    assert_eq!(read(&bin), "bin");
    assert_eq!(read(held_path_for(&bin, ID)), "other");
}

#[tokio::test]
async fn refuses_to_restore_over_a_file_that_is_at_the_original_path_now_nothing_moves() {
    let tmp = temp();
    let DiscSet { cue, bin, entries } = disc_set(&tmp);
    move_aside(&entries, ID, &io()).await;
    std::fs::write(&cue, "new").unwrap();
    let r = put_back(&entries, ID, &io()).await;
    assert!(!r.ok);
    assert!(r.message.contains(&cue), "{}", r.message);
    assert_eq!(r.restored, vec![]);
    assert_eq!(read(&cue), "new");
    assert!(!exists(&bin));
    assert!(exists(held_path_for(&bin, ID)));
}

#[tokio::test]
async fn counts_a_file_already_back_as_restored_and_says_which_one_is_gone() {
    let tmp = temp();
    let DiscSet { cue, bin, entries } = disc_set(&tmp);
    move_aside(&entries, ID, &io()).await;
    std::fs::rename(held_path_for(&bin, ID), &bin).unwrap();
    std::fs::remove_file(held_path_for(&cue, ID)).unwrap();
    let r = put_back(&entries, ID, &io()).await;
    assert!(r.ok);
    assert_eq!(r.left, vec![]);
    assert!(
        r.message.contains("Game.cue was no longer there"),
        "{}",
        r.message
    );
}

#[tokio::test]
async fn trashes_the_held_files_from_where_they_wait_and_stops_at_a_failure_the_rest_stays_held() {
    let tmp = temp();
    let DiscSet { cue, bin, entries } = disc_set(&tmp);
    move_aside(&entries, ID, &io()).await;
    let bin1 = io();
    let r = trash_held(&entries, ID, &bin1).await;
    assert!(r.ok);
    assert_eq!(r.left, vec![]);
    assert_eq!(
        *bin1.trashed.lock(),
        vec![held_path_for(&bin, ID), held_path_for(&cue, ID)]
    );
    assert!(!exists(psx(&tmp).join(HELD_DIR)));

    let again = disc_set(&tmp);
    move_aside(&again.entries, ID, &io()).await;
    let failing = TestIo {
        trash_failure: Some("no Recycle Bin on this drive"),
        ..io()
    };
    let r = trash_held(&again.entries, ID, &failing).await;
    assert!(!r.ok);
    assert_eq!(r.left, again.entries);
    assert!(exists(held_path_for(&again.bin, ID)));
}

#[tokio::test]
async fn never_trashes_or_renames_an_entry_that_is_not_one_of_its_own() {
    let tmp = temp();
    let outside = tmp.path().join("keep.txt");
    std::fs::write(&outside, "keep").unwrap();
    let bad = vec![entry(text(tmp.path().join("x.iso")), text(&outside))];
    let bin = io();
    assert!(!trash_held(&bad, ID, &bin).await.ok);
    assert!(bin.trashed.lock().is_empty());
    assert!(!put_back(&bad, ID, &bin).await.ok);
    assert!(!move_aside(&bad, ID, &bin).await.ok());
    assert_eq!(read(&outside), "keep");
}

#[tokio::test]
async fn leaves_a_holding_folder_that_still_has_something_else_in_it() {
    let tmp = temp();
    let DiscSet { entries, .. } = disc_set(&tmp);
    move_aside(&entries, ID, &io()).await;
    let other = psx(&tmp).join(HELD_DIR).join("other-123456");
    std::fs::create_dir_all(&other).unwrap();
    put_back(&entries, ID, &io()).await;
    assert!(exists(&other));
    assert!(!exists(psx(&tmp).join(HELD_DIR).join(ID)));
}
