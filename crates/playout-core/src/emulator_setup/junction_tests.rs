//! Port of `src/main/emulator-setup/junction.test.ts`.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use tempfile::TempDir;

use super::junction::test_hooks::{self, Hooks, HooksGuard};
use super::junction::{
    is_junction, link, merge_folder_into, move_entry, realpath, symlink_junction, JunctionFs,
    MergeResult,
};
use crate::logger::{create_logger, Logger};
use crate::util::fs::{io_error_from_code, Stats};
use crate::util::paths::resolve;

/// The lines logged on this thread, by level (the TS tests passed a logger made of `vi.fn()`s).
pub(super) struct LogCapture {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    fn of(&self, level: tracing::Level) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, text)| text.clone())
            .collect()
    }

    pub(super) fn infos(&self) -> Vec<String> {
        self.of(tracing::Level::INFO)
    }

    pub(super) fn warns(&self) -> Vec<String> {
        self.of(tracing::Level::WARN)
    }
}

struct CaptureSubscriber {
    lines: Arc<Mutex<Vec<(tracing::Level, String)>>>,
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
pub(super) fn capturing_logger(scope: &str) -> (Logger, LogCapture) {
    let log = create_logger(scope);
    let lines = Arc::new(Mutex::new(Vec::new()));
    let guard = tracing::subscriber::set_default(CaptureSubscriber {
        lines: lines.clone(),
    });
    (
        log,
        LogCapture {
            lines,
            _guard: guard,
        },
    )
}

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
    log: Logger,
    logs: LogCapture,
}

fn setup() -> Fixture {
    let tmp = tempfile::Builder::new()
        .prefix("playout-junction-")
        .tempdir()
        .expect("temp dir");
    let dir = tmp.path().to_path_buf();
    let (log, logs) = capturing_logger("junction-test");
    Fixture {
        _tmp: tmp,
        dir,
        log,
        logs,
    }
}

fn norm(p: impl AsRef<Path>) -> String {
    let text = p.as_ref().to_string_lossy().into_owned();
    let bare = text.strip_prefix(r"\\?\").unwrap_or(&text);
    resolve(bare).to_string_lossy().to_lowercase()
}

fn read(p: impl AsRef<Path>) -> String {
    String::from_utf8(std::fs::read(p).expect("read")).expect("utf8")
}

fn write(p: impl AsRef<Path>, text: &str) {
    std::fs::write(p, text).expect("write");
}

fn mkdirs(p: impl AsRef<Path>) {
    std::fs::create_dir_all(p).expect("mkdir");
}

/// `(await readdir(path)).sort()`.
fn readdir(p: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(p)
        .expect("readdir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|n| n.to_string()).collect()
}

fn readlink(p: impl AsRef<Path>) -> PathBuf {
    std::fs::read_link(p).expect("readlink")
}

// --- link ---

#[tokio::test]
async fn creates_the_target_the_parent_folders_and_a_junction() {
    let f = setup();
    let target = f.dir.join("D").join("saves").join("x");
    let lp = f.dir.join("E").join("deep").join("memcards");
    link(&lp, &target, &f.log, None).await.unwrap();
    assert!(is_junction(&lp).await.unwrap());
    assert_eq!(norm(readlink(&lp)), norm(&target));
    write(lp.join("a.mcd"), "data");
    assert_eq!(read(target.join("a.mcd")), "data");
}

// Upper-casing the whole path names the same folder only where paths compare without case.
#[cfg(windows)]
#[tokio::test]
async fn is_idempotent_when_the_junction_already_points_at_the_target() {
    let f = setup();
    let target = f.dir.join("T");
    let lp = f.dir.join("L");
    link(&lp, &target, &f.log, None).await.unwrap();
    let before = std::fs::symlink_metadata(&lp).unwrap().created().unwrap();
    link(
        &lp,
        PathBuf::from(target.to_string_lossy().to_uppercase()),
        &f.log,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::symlink_metadata(&lp).unwrap().created().unwrap(),
        before
    );
    assert!(f.logs.infos().is_empty());
}

#[tokio::test]
async fn re_points_a_junction_without_deleting_through_it() {
    let f = setup();
    let old_t = f.dir.join("old");
    let new_t = f.dir.join("new");
    let lp = f.dir.join("L");
    link(&lp, &old_t, &f.log, None).await.unwrap();
    write(old_t.join("keep.sav"), "x");
    link(&lp, &new_t, &f.log, None).await.unwrap();
    assert_eq!(norm(readlink(&lp)), norm(&new_t));
    assert_eq!(read(old_t.join("keep.sav")), "x");
    assert!(readdir(&new_t).is_empty());
}

#[tokio::test]
async fn re_points_a_junction_whose_target_was_deleted() {
    let f = setup();
    let old_t = f.dir.join("old");
    let lp = f.dir.join("L");
    link(&lp, &old_t, &f.log, None).await.unwrap();
    std::fs::remove_dir_all(&old_t).unwrap();
    link(&lp, f.dir.join("new"), &f.log, None).await.unwrap();
    assert_eq!(norm(readlink(&lp)), norm(f.dir.join("new")));
}

#[tokio::test]
async fn moves_a_real_folder_into_the_target_and_replaces_it_with_a_junction() {
    let f = setup();
    let lp = f.dir.join("L");
    let target = f.dir.join("T");
    mkdirs(lp.join("sub"));
    write(lp.join("a.txt"), "a");
    write(lp.join("sub").join("b.txt"), "b");
    link(&lp, &target, &f.log, None).await.unwrap();
    assert!(is_junction(&lp).await.unwrap());
    assert_eq!(read(target.join("a.txt")), "a");
    assert_eq!(read(target.join("sub").join("b.txt")), "b");
    assert_eq!(readdir(&f.dir), names(&["L", "T"]));
}

#[tokio::test]
async fn keeps_leftovers_that_already_exist_in_the_target_in_playout_old() {
    let f = setup();
    let lp = f.dir.join("L");
    let target = f.dir.join("T");
    mkdirs(&lp);
    mkdirs(&target);
    write(lp.join("same.txt"), "from link");
    write(lp.join("new.txt"), "new");
    write(target.join("same.txt"), "from target");
    mkdirs(f.dir.join("L.playout-old"));
    link(&lp, &target, &f.log, None).await.unwrap();
    assert_eq!(read(target.join("same.txt")), "from target");
    assert_eq!(read(target.join("new.txt")), "new");
    assert_eq!(
        read(f.dir.join("L.playout-old-2").join("same.txt")),
        "from link"
    );
    assert_eq!(f.logs.warns().len(), 1);
    assert!(is_junction(&lp).await.unwrap());
}

#[tokio::test]
async fn throws_when_a_file_is_in_the_way() {
    let f = setup();
    let lp = f.dir.join("L");
    write(&lp, "x");
    let err = link(&lp, f.dir.join("T"), &f.log, None)
        .await
        .expect_err("a file is in the way");
    assert!(
        err.to_string().contains("file is in the way"),
        "unexpected error: {err}"
    );
    assert_eq!(read(&lp), "x");
}

// --- link: when the volume cannot hold a junction ---

/// `symlink` fails with EINVAL, as on a volume without reparse points.
struct FailingFs;

#[async_trait]
impl JunctionFs for FailingFs {
    async fn symlink(&self, _target: &Path, _path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "EINVAL: invalid argument, symlink",
        ))
    }

    async fn stat(&self, path: &Path) -> io::Result<Stats> {
        tokio::fs::metadata(path).await
    }

    async fn realpath(&self, path: &Path) -> io::Result<PathBuf> {
        realpath(path).await
    }
}

/// `symlink` makes the junction, but to another folder.
struct WrongFs {
    elsewhere: PathBuf,
}

#[async_trait]
impl JunctionFs for WrongFs {
    async fn symlink(&self, _target: &Path, path: &Path) -> io::Result<()> {
        symlink_junction(&self.elsewhere, path).await
    }

    async fn stat(&self, path: &Path) -> io::Result<Stats> {
        tokio::fs::metadata(path).await
    }

    async fn realpath(&self, path: &Path) -> io::Result<PathBuf> {
        realpath(path).await
    }
}

#[tokio::test]
async fn leaves_a_real_folder_untouched_and_explains_why() {
    let f = setup();
    let lp = f.dir.join("L");
    let target = f.dir.join("T");
    mkdirs(lp.join("sub"));
    write(lp.join("a.txt"), "a");
    write(lp.join("sub").join("b.txt"), "b");
    let err = link(&lp, &target, &f.log, Some(&FailingFs))
        .await
        .expect_err("the volume cannot hold a junction");
    let expected = Regex::new(
        r"^Could not link .*L to .*T: EINVAL.*The Emulation folder must be on a local NTFS drive\.$",
    )
    .unwrap();
    assert!(
        expected.is_match(&err.to_string()),
        "unexpected error: {err}"
    );
    assert!(!is_junction(&lp).await.unwrap());
    assert_eq!(read(lp.join("a.txt")), "a");
    assert_eq!(read(lp.join("sub").join("b.txt")), "b");
    assert!(readdir(&target).is_empty());
    assert_eq!(readdir(&f.dir), names(&["L", "T"]));
}

#[tokio::test]
async fn keeps_an_existing_junction_when_re_pointing_fails() {
    let f = setup();
    let old_t = f.dir.join("old");
    let lp = f.dir.join("L");
    link(&lp, &old_t, &f.log, None).await.unwrap();
    let err = link(&lp, f.dir.join("new"), &f.log, Some(&FailingFs))
        .await
        .expect_err("the volume cannot hold a junction");
    assert!(
        err.to_string().contains("Could not link"),
        "unexpected error: {err}"
    );
    assert_eq!(norm(readlink(&lp)), norm(&old_t));
}

#[tokio::test]
async fn rejects_and_removes_a_probe_junction_that_resolves_somewhere_else() {
    let f = setup();
    let lp = f.dir.join("L");
    mkdirs(&lp);
    write(lp.join("a.txt"), "a");
    let elsewhere = f.dir.join("elsewhere");
    mkdirs(&elsewhere);
    let wrong_fs = WrongFs { elsewhere };
    let err = link(&lp, f.dir.join("T"), &f.log, Some(&wrong_fs))
        .await
        .expect_err("the probe resolves somewhere else");
    assert!(
        err.to_string().contains("resolves to"),
        "unexpected error: {err}"
    );
    assert_eq!(read(lp.join("a.txt")), "a");
    assert_eq!(readdir(&f.dir), names(&["L", "T", "elsewhere"]));
}

#[tokio::test]
async fn replaces_a_stale_probe_junction_or_empty_probe_folder() {
    let f = setup();
    let target = f.dir.join("T");
    symlink_junction(&f.dir.join("gone"), &f.dir.join("L.playout-new"))
        .await
        .unwrap();
    link(f.dir.join("L"), &target, &f.log, None).await.unwrap();
    mkdirs(f.dir.join("M.playout-new"));
    link(f.dir.join("M"), &target, &f.log, None).await.unwrap();
    assert_eq!(readdir(&f.dir), names(&["L", "M", "T"]));
    assert!(is_junction(f.dir.join("L")).await.unwrap());
    assert!(is_junction(f.dir.join("M")).await.unwrap());
}

#[tokio::test]
async fn never_removes_a_probe_folder_that_holds_data() {
    let f = setup();
    let lp = f.dir.join("L");
    mkdirs(&lp);
    mkdirs(f.dir.join("L.playout-new"));
    write(f.dir.join("L.playout-new").join("x.sav"), "x");
    let err = link(&lp, f.dir.join("T"), &f.log, None)
        .await
        .expect_err("the probe folder holds data");
    assert!(
        err.to_string().contains("in the way"),
        "unexpected error: {err}"
    );
    assert_eq!(read(f.dir.join("L.playout-new").join("x.sav")), "x");
    assert!(!is_junction(&lp).await.unwrap());
}

// --- isJunction ---

#[tokio::test]
async fn is_false_for_a_missing_path_a_folder_and_a_file() {
    let f = setup();
    write(f.dir.join("f"), "");
    assert!(!is_junction(f.dir.join("missing")).await.unwrap());
    assert!(!is_junction(&f.dir).await.unwrap());
    assert!(!is_junction(f.dir.join("f")).await.unwrap());
}

// --- moveEntry across drives ---

/// Runs with `fs.rename` failing (with the error `when` gives) for some paths, until the guard is dropped.
fn fail_rename(
    when: impl Fn(&Path, &Path) -> Option<io::Error> + Send + Sync + 'static,
) -> HooksGuard {
    test_hooks::install(Hooks {
        rename: Some(Arc::new(move |a: PathBuf, b: PathBuf| {
            let failure = when(&a, &b);
            async move {
                match failure {
                    Some(err) => Err(err),
                    None => tokio::fs::rename(&a, &b).await,
                }
            }
            .boxed()
        })),
        readdir: None,
    })
}

/// EIO is not one of the short locks rename_retry waits out, so a failure is immediate.
fn errno(code: &str) -> io::Error {
    io_error_from_code(code)
}

#[tokio::test]
async fn copies_to_a_playout_new_name_and_renames_it_into_place_replacing_a_copy_cut_short_earlier()
{
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    mkdirs(from.join("USRDIR"));
    write(from.join("USRDIR").join("EBOOT.BIN"), "whole update");
    // What an earlier move left when PlayOut closed mid-copy.
    let partial = PathBuf::from(format!("{}.playout-new", to.display()));
    mkdirs(partial.join("USRDIR"));
    write(partial.join("USRDIR").join("EBOOT.BIN"), "wh");
    let stuck = from.clone();
    {
        let _spy = fail_rename(move |a, _b| (a == stuck).then(|| errno("EXDEV")));
        move_entry(&from, &to).await.unwrap();
    }
    assert_eq!(read(to.join("USRDIR").join("EBOOT.BIN")), "whole update");
    assert_eq!(readdir(&f.dir), names(&["to"]));
}

// --- mergeFolderInto ---

#[tokio::test]
async fn renames_the_whole_folder_when_the_destination_is_missing() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("deep").join("to");
    mkdirs(from.join("game").join("BLUS1"));
    write(from.join("game").join("BLUS1").join("PARAM.SFO"), "p");
    assert_eq!(
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap(),
        MergeResult {
            conflicts: 0,
            left: 0
        }
    );
    assert_eq!(read(to.join("game").join("BLUS1").join("PARAM.SFO")), "p");
    assert_eq!(readdir(&f.dir), names(&["deep"]));
}

#[tokio::test]
async fn removes_a_junction_in_the_source_while_its_target_stays_intact() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    let target = f.dir.join("saves");
    mkdirs(&target);
    write(target.join("save.dat"), "save");
    mkdirs(from.join("home").join("u"));
    symlink_junction(&target, &from.join("home").join("u").join("trophy"))
        .await
        .unwrap();
    write(from.join("home").join("u").join("name"), "Me");
    mkdirs(to.join("home").join("u"));
    assert_eq!(
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap(),
        MergeResult {
            conflicts: 0,
            left: 0
        }
    );
    assert_eq!(readdir(to.join("home").join("u")), names(&["name"]));
    assert_eq!(read(target.join("save.dat")), "save");
    assert_eq!(readdir(&f.dir), names(&["saves", "to"]));
}

#[tokio::test]
async fn merges_a_real_savedata_folder_into_the_target_of_a_savedata_junction_at_the_destination() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    let saves = f.dir.join("saves");
    mkdirs(saves.join("BLUS1-OLD"));
    write(saves.join("BLUS1-OLD").join("DATA"), "kept");
    write(saves.join("shared.dat"), "link side");
    mkdirs(to.join("home").join("u"));
    symlink_junction(&saves, &to.join("home").join("u").join("savedata"))
        .await
        .unwrap();
    let from_saves = from.join("home").join("u").join("savedata");
    mkdirs(from_saves.join("BLUS1-SAVE"));
    write(from_saves.join("BLUS1-SAVE").join("DATA"), "new");
    write(from_saves.join("shared.dat"), "from side");
    // One conflict (shared.dat), nothing failed: the source is set aside as .playout-old.
    assert_eq!(
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap(),
        MergeResult {
            conflicts: 1,
            left: 0
        }
    );
    assert!(is_junction(to.join("home").join("u").join("savedata"))
        .await
        .unwrap());
    assert_eq!(read(saves.join("BLUS1-SAVE").join("DATA")), "new");
    assert_eq!(read(saves.join("BLUS1-OLD").join("DATA")), "kept");
    // A file already at the link's target wins; the other is kept aside.
    assert_eq!(read(saves.join("shared.dat")), "link side");
    assert_eq!(
        read(
            PathBuf::from(format!("{}.playout-old", from.display()))
                .join("home")
                .join("u")
                .join("savedata")
                .join("shared.dat")
        ),
        "from side"
    );
    assert_eq!(readdir(&f.dir), names(&["from.playout-old", "saves", "to"]));
}

#[tokio::test]
async fn leaves_an_entry_that_fails_to_move_in_the_source_no_playout_old_moving_the_rest() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    for g in ["A", "B", "C"] {
        mkdirs(from.join("game").join(g));
        write(from.join("game").join(g).join("f"), g);
    }
    mkdirs(to.join("game"));
    // B's folder cannot be renamed (so it is walked) and its file cannot be moved either.
    let stuck = [
        from.join("game").join("B"),
        from.join("game").join("B").join("f"),
    ];
    let result = {
        let _spy = fail_rename(move |a, _b| stuck.iter().any(|s| s == a).then(|| errno("EIO")));
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap()
    };
    assert_eq!(
        result,
        MergeResult {
            conflicts: 0,
            left: 1
        }
    );
    assert_eq!(read(to.join("game").join("A").join("f")), "A");
    assert_eq!(read(to.join("game").join("C").join("f")), "C");
    assert!(std::fs::metadata(to.join("game").join("B").join("f")).is_err());
    // Left where it was for the next run; nothing is set aside.
    assert_eq!(read(from.join("game").join("B").join("f")), "B");
    assert_eq!(readdir(from.join("game")), names(&["B"]));
    assert_eq!(readdir(&f.dir), names(&["from", "to"]));
    assert!(f
        .logs
        .warns()
        .iter()
        .any(|w| w.contains("could not be moved")));
}

#[tokio::test]
async fn walks_a_folder_whose_whole_rename_fails_a_lock_or_another_volume_dropping_its_links() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    let target = f.dir.join("saves");
    mkdirs(&target);
    write(target.join("save.dat"), "save");
    mkdirs(from.join("home").join("u"));
    write(from.join("home").join("u").join("name"), "Me");
    symlink_junction(&target, &from.join("home").join("u").join("savedata"))
        .await
        .unwrap();
    symlink_junction(&target, &from.join("trophy"))
        .await
        .unwrap();
    // The whole folder and its subfolders fail to rename (another volume): all are walked.
    let stuck = [from.clone(), from.join("home"), from.join("home").join("u")];
    let result = {
        let _spy = fail_rename(move |a, _b| stuck.iter().any(|s| s == a).then(|| errno("EXDEV")));
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap()
    };
    assert_eq!(
        result,
        MergeResult {
            conflicts: 0,
            left: 0
        }
    );
    assert_eq!(read(to.join("home").join("u").join("name")), "Me");
    assert_eq!(readdir(&to), names(&["home"]));
    assert_eq!(readdir(to.join("home").join("u")), names(&["name"]));
    assert_eq!(read(target.join("save.dat")), "save");
    assert_eq!(readdir(&f.dir), names(&["saves", "to"]));
}

#[tokio::test]
async fn keeps_a_file_written_into_the_source_while_it_ran_left_in_place_never_deleted() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    mkdirs(from.join("game").join("A"));
    write(from.join("game").join("A").join("f"), "A");
    mkdirs(to.join("game"));
    let late = from.join("game").join("LATE").join("download.part");
    // Right after A moves, a download writes a new file into the source.
    let (moved, written) = (from.join("game").join("A"), late.clone());
    let spy = test_hooks::install(Hooks {
        rename: Some(Arc::new(move |a: PathBuf, b: PathBuf| {
            let (moved, written) = (moved.clone(), written.clone());
            async move {
                tokio::fs::rename(&a, &b).await?;
                if a == moved {
                    tokio::fs::create_dir_all(written.parent().expect("parent")).await?;
                    tokio::fs::write(&written, "late").await?;
                }
                Ok(())
            }
            .boxed()
        })),
        readdir: None,
    });
    let result = merge_folder_into(&from, &to, &f.log, "T").await;
    drop(spy);
    let result = result.unwrap();
    assert_eq!(result.conflicts, 0);
    assert!(result.left >= 1);
    assert_eq!(read(to.join("game").join("A").join("f")), "A");
    assert_eq!(read(&late), "late");
    assert_eq!(readdir(&f.dir), names(&["from", "to"]));
}

#[tokio::test]
async fn reports_the_source_as_left_when_setting_it_aside_as_playout_old_fails() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    mkdirs(&from);
    write(from.join("f"), "from");
    mkdirs(&to);
    write(to.join("f"), "to");
    let result = {
        let _spy = fail_rename(|_a, b| {
            b.to_string_lossy()
                .ends_with(".playout-old")
                .then(|| errno("EIO"))
        });
        merge_folder_into(&from, &to, &f.log, "T").await.unwrap()
    };
    assert_eq!(
        result,
        MergeResult {
            conflicts: 1,
            left: 1
        }
    );
    assert_eq!(read(from.join("f")), "from");
    assert_eq!(read(to.join("f")), "to");
    assert!(f
        .logs
        .warns()
        .iter()
        .any(|w| w.contains("could not be set aside")));
}

#[tokio::test]
async fn counts_a_folder_it_cannot_read_as_left() {
    let f = setup();
    let from = f.dir.join("from");
    let to = f.dir.join("to");
    mkdirs(from.join("locked"));
    write(from.join("locked").join("f"), "x");
    mkdirs(to.join("locked"));
    let locked = from.join("locked");
    let spy = test_hooks::install(Hooks {
        rename: None,
        readdir: Some(Arc::new(move |p: PathBuf| {
            let refused = p == locked;
            async move {
                if refused {
                    return Err(errno("EACCES"));
                }
                let mut entries = tokio::fs::read_dir(&p).await?;
                let mut names = Vec::new();
                while let Some(entry) = entries.next_entry().await? {
                    names.push(entry.file_name());
                }
                Ok(names)
            }
            .boxed()
        })),
    });
    let result = merge_folder_into(&from, &to, &f.log, "T").await;
    drop(spy);
    assert_eq!(
        result.unwrap(),
        MergeResult {
            conflicts: 0,
            left: 1
        }
    );
    assert_eq!(read(from.join("locked").join("f")), "x");
    assert!(f
        .logs
        .warns()
        .iter()
        .any(|w| w.contains("could not be read")));
}

#[tokio::test]
async fn leaves_a_junction_or_a_missing_source_alone() {
    let f = setup();
    let target = f.dir.join("real");
    mkdirs(&target);
    write(target.join("f"), "x");
    symlink_junction(&target, &f.dir.join("from"))
        .await
        .unwrap();
    assert_eq!(
        merge_folder_into(f.dir.join("from"), f.dir.join("to"), &f.log, "T")
            .await
            .unwrap(),
        MergeResult {
            conflicts: 0,
            left: 0
        }
    );
    assert_eq!(
        merge_folder_into(f.dir.join("missing"), f.dir.join("to"), &f.log, "T")
            .await
            .unwrap(),
        MergeResult {
            conflicts: 0,
            left: 0
        }
    );
    assert_eq!(readdir(&f.dir), names(&["from", "real"]));
    assert_eq!(read(target.join("f")), "x");
}
