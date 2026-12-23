use std::fs;

use regex::Regex;

use crate::diag_log::{create_diag_log, old_file, stamp, NO_DIAG};

#[test]
fn writes_each_line_to_disk_at_once_with_a_timestamp_creating_the_folder() {
    let dir = tempfile::Builder::new()
        .prefix("playout-diag-")
        .tempdir()
        .unwrap();
    let file = dir.path().join("logs").join("install-size.log");
    let diag = create_diag_log(&file);
    diag.line("first");
    // On disk already: no flush, no await.
    let text = fs::read_to_string(&file).unwrap();
    let re = Regex::new(r"^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}\.\d{3} first\n$").unwrap();
    assert!(re.is_match(&text), "unexpected line: {text:?}");
    diag.line("second");
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(text.split('\n').filter(|l| !l.is_empty()).count(), 2);
}

#[test]
fn never_throws_even_when_the_file_cannot_be_written() {
    let dir = tempfile::Builder::new()
        .prefix("playout-diag-")
        .tempdir()
        .unwrap();
    let diag = create_diag_log(dir.path().join("a-file").join("x.log"));
    fs::write(dir.path().join("a-file"), "not a folder").unwrap();
    diag.line("lost");
    assert!(!dir.path().join("a-file").join("x.log").exists());
}

// Not in the TypeScript tests: the parts the port had to write by hand.

#[test]
fn no_diag_writes_nowhere() {
    let diag = NO_DIAG;
    assert_eq!(diag.file, "");
    diag.line("nothing");
    NO_DIAG.clone().line("nothing");
}

#[test]
fn the_stamp_is_local_time_with_milliseconds() {
    use chrono::{Local, TimeZone, Timelike};
    let date = Local
        .with_ymd_and_hms(2026, 11, 3, 19, 46, 22)
        .single()
        .unwrap()
        .with_nanosecond(294_000_000)
        .unwrap();
    assert_eq!(stamp(&date), "2026-11-03 19:46:22.294");
    let date = Local
        .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
        .single()
        .unwrap();
    assert_eq!(stamp(&date), "2026-01-02 03:04:05.000");
}

#[test]
fn the_previous_file_is_kept_as_old_log() {
    assert_eq!(old_file("a/memory.log"), "a/memory.old.log");
    assert_eq!(old_file("a/memory"), "a/memory.old.log");
    assert_eq!(old_file("a/x.log.log"), "a/x.log.old.log");
}

#[test]
fn clones_share_the_file() {
    let dir = tempfile::Builder::new()
        .prefix("playout-diag-")
        .tempdir()
        .unwrap();
    let file = dir.path().join("x.log");
    let diag = create_diag_log(&file);
    let other = diag.clone();
    diag.line("one");
    other.line("two");
    assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), 2);
    assert_eq!(other.file(), file.as_path());
}

#[test]
fn a_file_over_5_mb_is_kept_as_old_log_and_a_new_one_started() {
    let dir = tempfile::Builder::new()
        .prefix("playout-diag-")
        .tempdir()
        .unwrap();
    let file = dir.path().join("x.log");
    let old = dir.path().join("x.old.log");
    // At the limit exactly: still appended to.
    fs::write(&file, vec![b'a'; 5 * 1024 * 1024]).unwrap();
    let diag = create_diag_log(&file);
    diag.line("at the limit");
    assert!(!old.exists());
    diag.line("over it");
    assert!(fs::metadata(&old).unwrap().len() > 5 * 1024 * 1024);
    let text = fs::read_to_string(&file).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.ends_with(" over it\n"));
}
