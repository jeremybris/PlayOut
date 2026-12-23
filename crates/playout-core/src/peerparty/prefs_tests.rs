//! Port of `src/main/peerparty/prefs.test.ts`.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tempfile::TempDir;

use super::prefs::ensure_portable_prefs;
use crate::logger::Logger;

/// A scratch folder (removed when dropped) and the `peerparty-data` path inside it (not made yet).
fn scratch() -> (TempDir, PathBuf) {
    let tmp = tempfile::Builder::new()
        .prefix("playout-peerparty-")
        .tempdir()
        .expect("a temp folder");
    let dir = tmp.path().join("peerparty-data");
    (tmp, dir)
}

fn read(dir: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(dir.join("ui.json")).expect("ui.json")).expect("JSON")
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("the folder")
        .map(|e| {
            e.expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn makes_the_data_folder_and_writes_only_the_home_button_setting_when_there_is_no_ui_json() {
    let (_tmp, dir) = scratch();
    let log = Logger::silent();
    assert!(ensure_portable_prefs(&dir, &log).await.expect("prefs"));
    assert_eq!(
        read(&dir),
        json!({ "prefs": { "hotkeys": { "guide": false } } })
    );
    assert_eq!(names(&dir), vec!["ui.json".to_string()]);
}

#[tokio::test]
async fn turns_the_home_button_off_and_keeps_every_other_setting() {
    let (_tmp, dir) = scratch();
    let log = Logger::silent();
    ensure_portable_prefs(&dir, &log).await.expect("prefs");
    fs::write(
        dir.join("ui.json"),
        json!({
            "ui_version": 3,
            "games": { "a": { "overlay": true } },
            "prefs": { "name": "Jo", "hotkeys": { "guide": true, "shift_tab": false, "chord": 5 } }
        })
        .to_string(),
    )
    .expect("write");
    assert!(ensure_portable_prefs(&dir, &log).await.expect("prefs"));
    assert_eq!(
        read(&dir),
        json!({
            "ui_version": 3,
            "games": { "a": { "overlay": true } },
            "prefs": { "name": "Jo", "hotkeys": { "guide": false, "shift_tab": false, "chord": 5 } }
        })
    );
    // Already off: nothing is written.
    assert!(!ensure_portable_prefs(&dir, &log).await.expect("prefs"));
}

#[tokio::test]
async fn leaves_a_file_it_cannot_read_as_settings_alone() {
    let (_tmp, dir) = scratch();
    let log = Logger::silent();
    ensure_portable_prefs(&dir, &log).await.expect("prefs");
    fs::write(dir.join("ui.json"), "{ broken").expect("write");
    assert!(!ensure_portable_prefs(&dir, &log).await.expect("prefs"));
    fs::write(dir.join("ui.json"), "[1]").expect("write");
    assert!(!ensure_portable_prefs(&dir, &log).await.expect("prefs"));
    assert_eq!(
        fs::read_to_string(dir.join("ui.json")).expect("ui.json"),
        "[1]"
    );
}
