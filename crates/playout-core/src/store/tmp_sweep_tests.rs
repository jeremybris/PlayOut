// Port of src/main/store/tmp-sweep.test.ts.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::tmp_sweep::{orphan_tmp_pid, sweep_orphan_tmp_files, TmpSweepOptions, TmpSweepResult};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The sweep's clock, 10 minutes ahead: a file written now (its creation and change times are now too) is old by
/// it, and one last written at LATER is recent.
struct Clock {
    old: SystemTime,
    sweep_now: i64,
    later: SystemTime,
}

fn clock() -> Clock {
    let now = SystemTime::now();
    let sweep_now = now_ms() + 10 * 60_000;
    Clock {
        old: now - Duration::from_secs(60 * 60),
        sweep_now,
        later: UNIX_EPOCH + Duration::from_millis((sweep_now - 60_000) as u64),
    }
}

fn file(clock: &Clock, path: &Path, text: &str, old: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    let handle = fs::OpenOptions::new().write(true).open(path).unwrap();
    let time = if old { clock.old } else { clock.later };
    handle
        .set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))
        .unwrap();
}

#[test]
fn reads_the_pid_of_every_temp_name_playout_writes_and_nothing_else() {
    assert_eq!(orphan_tmp_pid("library.json.1234.tmp"), Some(1234));
    assert_eq!(orphan_tmp_pid("ra-scans.json.32176.5.tmp"), Some(32176));
    assert_eq!(orphan_tmp_pid("index.json.88.a1b2c3d4.tmp"), Some(88));
    assert_eq!(orphan_tmp_pid("prefs.json.playout-77.tmp"), Some(77));
    for name in [
        "library.json",
        "library.json.bak",
        "library.json.bak.1",
        "library.json.tmp",
        "updates.json.tmp",
        "library.json.1234.tmp.bak",
        "notes.tmp",
    ] {
        assert_eq!(orphan_tmp_pid(name), None, "{name}");
    }
}

#[tokio::test]
async fn removes_old_temp_files_of_other_pids_in_the_folder_and_its_store_folders_keeping_everything_else(
) {
    let tmp = tempfile::Builder::new()
        .prefix("playout-tmp-sweep-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();
    let c = clock();
    file(&c, &dir.join("library.json"), "{}", true);
    file(&c, &dir.join("library.json.bak"), "x", true);
    file(&c, &dir.join("library.json.111.tmp"), "12345", true);
    file(&c, &dir.join("accounts.json.222.tmp"), "123", true);
    file(
        &c,
        &dir.join("game-database").join("sent.json.333.tmp"),
        "1",
        true,
    );
    file(
        &c,
        &dir.join("retroachievements")
            .join("ra-scans.json.444.2.tmp"),
        "1",
        true,
    );
    // The running process's own, a recent one, a folder too deep and Chromium's folders are left alone.
    file(&c, &dir.join("settings.json.999.tmp"), "x", true);
    file(&c, &dir.join("sessions.json.555.tmp"), "x", false);
    file(
        &c,
        &dir.join("a").join("b").join("c").join("deep.json.666.tmp"),
        "x",
        true,
    );
    file(&c, &dir.join("Cache").join("x.json.777.tmp"), "x", true);

    let sweep_now = c.sweep_now;
    let result = sweep_orphan_tmp_files(
        dir,
        TmpSweepOptions {
            own_pid: Some(999),
            now: Some(Arc::new(move || sweep_now)),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        result,
        TmpSweepResult {
            removed: 4,
            bytes: 10
        }
    );
    let left = |path: &str| dir.join(path).exists();
    assert!(left("library.json"));
    assert!(left("library.json.bak"));
    assert!(!left("library.json.111.tmp"));
    assert!(!left("accounts.json.222.tmp"));
    assert!(!left("game-database/sent.json.333.tmp"));
    assert!(!left("retroachievements/ra-scans.json.444.2.tmp"));
    assert!(left("settings.json.999.tmp"));
    assert!(left("sessions.json.555.tmp"));
    assert!(left("a/b/c/deep.json.666.tmp"));
    assert!(left("Cache/x.json.777.tmp"));
}

#[tokio::test]
async fn keeps_a_temp_file_created_just_now_even_when_it_carries_an_old_modified_time_a_copy_keeping_its_source_time(
) {
    let tmp = tempfile::Builder::new()
        .prefix("playout-tmp-sweep-")
        .tempdir()
        .unwrap();
    let c = clock();
    file(&c, &tmp.path().join("save.bin.playout-12.tmp"), "x", true);
    let result = sweep_orphan_tmp_files(
        tmp.path(),
        TmpSweepOptions {
            own_pid: Some(999),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(result, TmpSweepResult::default());
}

// Port-only: Windows' change time is asked from the system, so a file whose every other time is old is still new by it.
#[cfg(windows)]
#[tokio::test]
async fn keeps_a_temp_file_changed_just_now_even_when_all_its_other_times_are_old() {
    use std::os::windows::fs::FileTimesExt;
    let tmp = tempfile::Builder::new()
        .prefix("playout-tmp-sweep-")
        .tempdir()
        .unwrap();
    let c = clock();
    let path = tmp.path().join("library.json.12.tmp");
    fs::write(&path, "x").unwrap();
    let times = fs::FileTimes::new()
        .set_accessed(c.old)
        .set_modified(c.old)
        .set_created(c.old);
    let handle = fs::OpenOptions::new().write(true).open(&path).unwrap();
    handle.set_times(times).unwrap();
    drop(handle);
    let options = |now: Option<i64>| TmpSweepOptions {
        own_pid: Some(999),
        now: now.map(|now| Arc::new(move || now) as Arc<dyn Fn() -> i64 + Send + Sync>),
        ..Default::default()
    };
    assert_eq!(
        sweep_orphan_tmp_files(tmp.path(), options(None)).await,
        TmpSweepResult::default()
    );
    // Ten minutes on, it is a leftover.
    assert_eq!(
        sweep_orphan_tmp_files(tmp.path(), options(Some(c.sweep_now))).await,
        TmpSweepResult {
            removed: 1,
            bytes: 1
        }
    );
}

#[tokio::test]
async fn never_rejects_for_a_missing_folder() {
    let tmp = tempfile::Builder::new()
        .prefix("playout-tmp-sweep-")
        .tempdir()
        .unwrap();
    let result =
        sweep_orphan_tmp_files(&tmp.path().join("missing"), TmpSweepOptions::default()).await;
    assert_eq!(result, TmpSweepResult::default());
}
