use std::path::Path;

use regex::Regex;

use super::overlay_page::{is_overlay_page, is_overlay_query};
use crate::testing::*;

#[test]
fn is_overlay_query_is_the_overlay_window_and_the_in_game_page_nothing_else() {
    assert!(is_overlay_query("?overlay=1"));
    assert!(is_overlay_query("?overlay=1&ingame=1"));
    assert!(is_overlay_query("?mock=1&overlay=1"));
    assert!(!is_overlay_query(""));
    assert!(!is_overlay_query("?overlay=0"));
    assert!(!is_overlay_query("?mock=1"));
}

#[test]
fn is_overlay_query_is_false_outside_a_browser_page() {
    ui_test(async {
        assert!(!is_overlay_page());
    });
}

/// The overlay keeps only the running game (overlay/running_game.rs): none of its components reads the library store.
#[test]
fn the_overlay_page_never_reads_the_library_store() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/overlay");
    let reads = Regex::new(r"\buse_library_store\b|\bLIBRARY_STORE\b|\bstate::library\b")
        .expect("static regex");
    let mut sources = 0;
    let mut readers: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the overlay's sources") {
        let path = entry.expect("an entry").path();
        let name = path
            .file_name()
            .expect("a name")
            .to_string_lossy()
            .into_owned();
        if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        sources += 1;
        if reads.is_match(&std::fs::read_to_string(&path).expect("a source")) {
            readers.push(name);
        }
    }
    assert!(sources > 0);
    assert_eq!(readers, Vec::<String>::new());
}
