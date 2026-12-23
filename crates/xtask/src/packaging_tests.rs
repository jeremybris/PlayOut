// Packaging invariants: the port of scripts/packaging.test.mjs.
//
// What that file checked about package.json `dependencies` and electron-builder.yml `files:` (which npm packages
// and which folders end up in app.asar) has no counterpart: a Rust build links exactly the crates each Cargo.toml
// names and `cargo xtask dist` copies only the program, LICENSE and resources/ (dist_tests.rs). The checks of
// what the helper builds leave in resources/ and of screenshot's `assert_captured` are kept; the dependency
// checks are kept in the one form that still means something here (the page's crates never pull in the main
// process's).
use std::path::Path;

use crate::screenshot::{assert_captured, assert_captured_with};

fn root() -> std::path::PathBuf {
    crate::workspace_root()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The names in a manifest's `[dependencies]` table (not dev or build dependencies).
fn dependencies(manifest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut inside = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            inside = line == "[dependencies]";
            if let Some(name) = line
                .strip_prefix("[dependencies.")
                .and_then(|l| l.strip_suffix(']'))
            {
                out.push(name.to_string());
            }
            continue;
        }
        if inside && !line.starts_with('#') {
            if let Some(name) = line.split(['=', '.', ' ']).next().filter(|n| !n.is_empty()) {
                out.push(name.to_string());
            }
        }
    }
    out
}

// describe('package.json dependencies')

#[test]
fn xtask_depends_on_no_crate_of_the_workspace() {
    // The tooling must build and run while the app's crates do not.
    let deps = dependencies(&read(&root().join("crates/xtask/Cargo.toml")));
    assert!(!deps.is_empty());
    for name in &deps {
        assert!(
            !name.starts_with("playout"),
            "xtask must not depend on {name}"
        );
    }
}

#[test]
fn the_shared_crate_and_the_page_do_not_pull_in_the_main_process() {
    // The original kept renderer-only packages out of app.asar; here the direction that matters is that
    // playout-shared (used by every side) and playout-ui (the page) never depend on playout-core.
    for krate in ["playout-shared", "playout-ui"] {
        let manifest = root().join("crates").join(krate).join("Cargo.toml");
        // Written by another part of the port: checked when it is there.
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let deps = dependencies(&text);
        assert!(
            !deps.iter().any(|d| d == "playout-core"),
            "{krate} must not depend on playout-core"
        );
        assert!(
            !deps.iter().any(|d| d == "xtask"),
            "{krate} must not depend on xtask"
        );
    }
}

#[test]
fn reads_the_dependencies_table_only() {
    let manifest = "[package]\nname = \"x\"\n[dependencies]\n# a comment\nserde.workspace = true\nserde_json = \"1\"\ntokio = { version = \"1\" }\n[dependencies.windows]\nworkspace = true\n[dev-dependencies]\ntempfile = \"3\"\n";
    assert_eq!(
        dependencies(manifest),
        vec!["serde", "serde_json", "tokio", "windows"]
    );
}

// describe('resources/ingame (scripts/build-ingame-helper.mjs)')

#[test]
fn ships_the_in_game_overlay_helper_its_dll_and_the_licence_text() {
    for name in [
        "PlayOutIngame64.exe",
        "PlayOutOverlay64.dll",
        "LICENSES.txt",
    ] {
        assert!(
            root().join("resources").join("ingame").join(name).exists(),
            "resources/ingame/{name} is missing"
        );
    }
}

// The helper build (run by hand) embeds the root LICENSE; a LICENSE edit must reach the shipped copy too.
#[test]
fn carries_the_current_root_license_text() {
    let licence = read(&root().join("LICENSE")).replace("\r\n", "\n");
    let shipped =
        read(&root().join("resources").join("ingame").join("LICENSES.txt")).replace("\r\n", "\n");
    assert!(
        shipped.contains(licence.trim()),
        "resources/ingame/LICENSES.txt is out of date with LICENSE: rerun cargo xtask build-ingame-helper or edit it"
    );
}

// describe('resources/xbox (scripts/build-xbox-helper.mjs)')

#[test]
fn ships_the_helper_with_its_lgpl_codec_beside_it_and_the_licence_texts() {
    let dir = root().join("resources").join("xbox");
    for name in ["PlayOutXbox.exe", "LICENSES.txt"] {
        assert!(dir.join(name).exists(), "resources/xbox/{name} is missing");
    }
    let licences = read(&dir.join("LICENSES.txt"));
    for text in [
        "XISOSharp",
        "CHDSharp",
        "CCISharp",
        "ZArchiveSharp",
        "StfsSharp",
        "This product includes software developed by in <in@fishtank.com>",
    ] {
        assert!(
            licences.contains(text),
            "LICENSES.txt does not mention {text}"
        );
    }
    // PORT-NOTE: VendoredFlac.dll (CHDSharp's LGPL codec) belongs to the C# build of the helper. The Rust build
    // (cargo xtask build-xbox-helper) ships no such file, and then needs no LGPL text; while the C# build's
    // files are the ones in resources/xbox, both must be there together.
    let codec = dir.join("VendoredFlac.dll").exists();
    assert_eq!(
        codec,
        licences.contains("GNU LESSER GENERAL PUBLIC LICENSE"),
        "VendoredFlac.dll and the LGPL text in LICENSES.txt go together"
    );
}

// describe('screenshot.mjs assertCaptured')

fn fake_fs(mtime_ms: Option<f64>) -> impl Fn(&Path) -> Option<f64> {
    move |_| mtime_ms
}

#[test]
fn accepts_a_file_written_after_the_run_started() {
    assert!(assert_captured_with(Path::new("x.png"), 1000.0, &fake_fs(Some(1000.0))).is_ok());
    assert!(assert_captured_with(Path::new("x.png"), 1000.0, &fake_fs(Some(5000.0))).is_ok());
}

#[test]
fn rejects_a_missing_capture_the_exit_code_alone_cannot_tell_a_skipped_run() {
    let err = assert_captured_with(Path::new("x.png"), 1000.0, &fake_fs(None)).unwrap_err();
    assert!(err.to_string().contains("was not written"), "{err}");
}

#[test]
fn rejects_a_stale_capture_left_over_from_an_earlier_run() {
    let err = assert_captured_with(Path::new("x.png"), 1000.0, &fake_fs(Some(999.0))).unwrap_err();
    assert!(err.to_string().contains("was not updated"), "{err}");
    assert!(
        err.to_string()
            .contains("file time 1970-01-01T00:00:00.999Z predates this run"),
        "{err}"
    );
}

#[test]
fn uses_the_real_file_system_by_default() {
    let this = root()
        .join("crates")
        .join("xtask")
        .join("src")
        .join("screenshot.rs");
    let mtime = crate::screenshot::file_time_ms(&this).unwrap();
    assert!(assert_captured(&this, mtime).is_ok());
    let err = assert_captured(&root().join("does-not-exist.png"), 0.0).unwrap_err();
    assert!(err.to_string().contains("was not written"), "{err}");
}

// Not in the original: the screen names the command accepts.
#[test]
fn screenshot_refuses_a_screen_the_app_does_not_know() {
    use crate::screenshot::{wanted_screens, SCREENS};
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    assert_eq!(
        wanted_screens(&args(&["--no-build"])).unwrap().len(),
        SCREENS.len()
    );
    assert_eq!(
        wanted_screens(&args(&["detail", "--no-build", "search"])).unwrap(),
        vec!["detail", "search"]
    );
    let err = wanted_screens(&args(&["libary"])).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("unknown screen(s): libary (known: library, library-large, "),
        "{err}"
    );
}
