//! The installer keeps the user's folders beside PlayOut.exe (`src/main/installer-keep.test.ts`).
//!
//! The installer's uninstall step (run on every update too) empties PlayOut's install folder but for the folders it
//! names (build/installer.nsh, customRemoveFiles). Every folder PlayOut downloads into beside PlayOut.exe must be
//! named there, in both loops, or an update deletes it: 0.1.148 and earlier deleted installed recompilations.
//!
//! The NSIS script is the one that ships (`crates/xtask/assets/build/installer.nsh`); the builder's configuration
//! (`electron-builder.yml`) is read from the original sources kept in `upstream/`.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;

use playout_shared::upgrades::UPGRADES_FOLDER;
use playout_shared::vr_mods::VR_MODS_FOLDER;

fn upstream_file(parts: &[&str]) -> String {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("..");
    path.push("..");
    path.push("upstream");
    for part in parts {
        path.push(part);
    }
    std::fs::read_to_string(&path)
        .map(|text| text.replace("\r\n", "\n"))
        .unwrap_or_else(|err| panic!("{} could not be read: {err}", path.display()))
}

static NSH: LazyLock<String> =
    LazyLock::new(|| upstream_file(&["..", "crates", "xtask", "assets", "build", "installer.nsh"]));
static YML: LazyLock<String> = LazyLock::new(|| upstream_file(&["electron-builder.yml"]));

/// The two loops that walk the install folder (the update's cleanup and the uninstall's delete).
fn loops() -> Vec<&'static str> {
    NSH.split("FindFirst $R0 $R1 \"$INSTDIR\\*.*\"")
        .skip(1)
        .collect()
}

#[test]
fn has_the_update_loop_and_the_delete_loop() {
    assert_eq!(loops().len(), 2);
}

/// The original's two `for (const folder of KEPT_BESIDE_EXE) it(...)` loops: one module per kept folder.
macro_rules! kept_beside_exe {
    ($($module:ident => $folder:expr),+ $(,)?) => {$(
        mod $module {
            use super::*;

            // A reinstall after an uninstall goes to the recorded folder only when it kept these (never a build's
            // win-unpacked).
            #[test]
            fn reinstalls_into_a_recorded_folder_that_kept_it() {
                let folder: &str = $folder;
                let wanted = format!("${{FileExists}} \"$R2\\{folder}\\*.*\"");
                assert!(NSH.contains(&wanted), "{wanted} is missing");
            }

            #[test]
            fn is_kept_on_update_and_on_uninstall() {
                let folder: &str = $folder;
                let wanted = format!("${{AndIf}} $R1 != \"{folder}\"");
                for (index, text) in loops().into_iter().enumerate() {
                    assert!(text.contains(&wanted), "loop {index} lacks {wanted}");
                }
            }
        }
    )+};
}

kept_beside_exe! {
    emulators => "Emulators",
    emulation => "Emulation",
    recompilations => "Recompilations",
    vr_mods => VR_MODS_FOLDER,
    upgrades => UPGRADES_FOLDER,
}

// Never deleted, on an update or an uninstall (the user's rule).
#[test]
fn a_roms_folder_is_kept_in_both_loops() {
    for (index, text) in loops().into_iter().enumerate() {
        assert!(text.contains("${AndIf} $R1 != \"roms\""), "loop {index}");
    }
}

// RMDir /r follows junctions: on an uninstall it is only used on the program's own folders.
#[test]
fn an_uninstall_deletes_no_other_folder() {
    let last = loops()[1];
    let delete = last.find("RMDir /r").expect("a delete");
    let before = &last[..delete];
    assert!(before.contains("${If} $R1 == \"resources\"\n        ${OrIf} $R1 == \"locales\""));
    // The update moves only those away.
    assert!(loops()[0].contains("${If} $R1 != \"resources\"\n          ${AndIf} $R1 != \"locales\""));
    assert_eq!(last.matches("RMDir /r").count(), 1);
}

#[test]
fn removes_the_install_folder_itself_only_when_it_is_empty() {
    // (a kept Emulation folder keeps it)
    let plain = Regex::new(r"(?m)^\s*RMDir \$INSTDIR\s*$").expect("valid regex");
    let recursive = Regex::new(r#"(?m)RMDir /r "?\$INSTDIR"?\s*$"#).expect("valid regex");
    assert!(plain.is_match(&NSH));
    assert!(!recursive.is_match(&NSH));
}

// %APPDATA%\playout holds library.json (the favourites, with the list in the Emulation folder as their copy).
#[test]
fn never_deletes_playout_data_folder_on_uninstall() {
    let delete_app_data =
        Regex::new(r"(?m)^\s*deleteAppDataOnUninstall:\s*true").expect("valid regex");
    assert!(!delete_app_data.is_match(&YML));
}
