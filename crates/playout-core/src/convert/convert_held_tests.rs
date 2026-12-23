// A recompilation's test run after Delete moves a disc image aside into <its folder>\.playout-held while a conversion
// may run in the same folder: a stopped or refused run never removes that folder, nor takes it for its output.
//
// convert: the held disc image folder

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use playout_shared::convert::ConvertFormat;

use super::convert_service::{primary_output, remove_new};
use crate::services::held_files::HELD_DIR;

fn temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-held-")
        .tempdir()
        .unwrap()
}

/// `readdir(dir)`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn remove_new_leaves_a_playout_held_folder_made_during_the_run() {
    let tmp = temp();
    let dir = tmp.path();
    std::fs::write(dir.join("A.iso"), "a").unwrap();
    let before: HashSet<String> = names(dir).into_iter().collect();
    std::fs::write(dir.join("A.chd"), "partial").unwrap();
    let hold = dir.join(HELD_DIR).join("m3x9k2-4f7a1c");
    std::fs::create_dir_all(&hold).unwrap();
    std::fs::write(hold.join("B.iso"), "b").unwrap();
    remove_new(dir, &before).await;
    assert_eq!(names(dir), vec![".playout-held", "A.iso"]);
    assert_eq!(std::fs::read_to_string(hold.join("B.iso")).unwrap(), "b");
}

#[tokio::test]
async fn primary_output_never_picks_the_playout_held_folder() {
    let tmp = temp();
    let dir = tmp.path();
    let hold = dir.join(HELD_DIR).join("m3x9k2-4f7a1c");
    std::fs::create_dir_all(&hold).unwrap();
    std::fs::write(hold.join("B.chd"), "b").unwrap();
    let made = vec![HELD_DIR.to_string()];
    let folder_format = ConvertFormat {
        exts: vec![],
        folder: Some(true),
        ..Default::default()
    };
    let picked: Option<PathBuf> = primary_output(dir, &made, &folder_format).await.unwrap();
    assert_eq!(picked, None);
    let chd = ConvertFormat {
        exts: vec![".chd".to_string()],
        folder: Some(false),
        ..Default::default()
    };
    let picked: Option<PathBuf> = primary_output(dir, &made, &chd).await.unwrap();
    assert_eq!(picked, None);
    // Nothing moved out of it.
    assert_eq!(names(dir), vec![HELD_DIR]);
}
