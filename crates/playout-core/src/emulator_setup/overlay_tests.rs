//! Port of `src/main/emulator-setup/overlay.test.ts`.

use std::path::{Path, PathBuf, MAIN_SEPARATOR};

use tempfile::TempDir;

use super::junction::symlink_junction;
use super::overlay::{
    journal_of, keep_rule, overlay_folder, recover_overlay, OverlayOptions, RecoverOverlayResult,
};

fn setup() -> (TempDir, PathBuf) {
    let tmp = tempfile::Builder::new()
        .prefix("playout-overlay-")
        .tempdir()
        .expect("temp dir");
    let dir = tmp.path().to_path_buf();
    (tmp, dir)
}

fn read(p: impl AsRef<Path>) -> String {
    String::from_utf8(std::fs::read(p).expect("read")).expect("utf8")
}

fn put(p: impl AsRef<Path>, text: &str) {
    let p = p.as_ref();
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, text).expect("write");
}

/// `fs.readdir(path)`, sorted.
fn readdir(p: impl AsRef<Path>) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(p)
        .expect("readdir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `fs.access(path)` rejects.
fn missing(p: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(p).is_err()
}

fn backup(backup_dir: &Path) -> OverlayOptions {
    OverlayOptions {
        keep: None,
        backup_dir: backup_dir.to_path_buf(),
    }
}

// --- overlayFolder ---

#[tokio::test]
async fn replaces_the_build_files_adds_new_ones_and_keeps_everything_else() {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    put(src.join("emu.exe"), "v2");
    put(src.join("lib").join("a.dll"), "a2");
    put(src.join("lib").join("b.dll"), "b2");
    put(dst.join("emu.exe"), "v1");
    put(dst.join("lib").join("a.dll"), "a1");
    put(dst.join("settings.ini"), "mine");
    let o = overlay_folder(&src, &dst, backup(&dir.join("backup")))
        .await
        .unwrap();
    assert_eq!((o.replaced, o.added), (2, 1));
    assert_eq!(read(dst.join("emu.exe")), "v2");
    assert_eq!(read(dst.join("lib").join("b.dll")), "b2");
    assert_eq!(read(dst.join("settings.ini")), "mine");
    o.commit().await.unwrap();
    assert!(missing(dir.join("backup")));
}

#[tokio::test]
async fn keeps_installed_files_the_keep_rule_names_and_adds_them_when_missing() {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    put(src.join("portable.txt"), "default");
    put(src.join("config").join("x.yml"), "default");
    put(src.join("config").join("y.yml"), "default");
    put(dst.join("portable.txt"), "mine");
    put(dst.join("config").join("x.yml"), "mine");
    let o = overlay_folder(
        &src,
        &dst,
        OverlayOptions {
            backup_dir: dir.join("backup"),
            keep: Some(keep_rule(&["portable.txt", "config/"])),
        },
    )
    .await
    .unwrap();
    assert_eq!(read(dst.join("portable.txt")), "mine");
    assert_eq!(read(dst.join("config").join("x.yml")), "mine");
    assert_eq!(read(dst.join("config").join("y.yml")), "default");
    assert_eq!(o.skipped.len(), 2);
}

#[tokio::test]
async fn never_writes_through_a_junction_into_the_data_folder() {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    let data = dir.join("data-saves");
    put(src.join("saves").join("default.sav"), "build");
    put(data.join("game.sav"), "save");
    std::fs::create_dir_all(&dst).unwrap();
    symlink_junction(&data, &dst.join("saves")).await.unwrap();
    let o = overlay_folder(&src, &dst, backup(&dir.join("backup")))
        .await
        .unwrap();
    assert_eq!(o.skipped, vec!["saves".to_string()]);
    assert_eq!(readdir(&data), vec!["game.sav".to_string()]);
}

#[tokio::test]
async fn puts_the_folder_back_when_undone() {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    put(src.join("emu.exe"), "v2");
    put(src.join("new").join("n.dll"), "n");
    put(dst.join("emu.exe"), "v1");
    let o = overlay_folder(&src, &dst, backup(&dir.join("backup")))
        .await
        .unwrap();
    o.undo().await;
    assert_eq!(read(dst.join("emu.exe")), "v1");
    assert_eq!(readdir(&dst), vec!["emu.exe".to_string()]);
}

// --- keepRule ---

#[test]
fn matches_files_and_folders_any_case_and_separator() {
    let keep = keep_rule(&["portable.txt", "Config/"]);
    assert!(keep("PORTABLE.TXT"));
    assert!(keep(&format!("config{MAIN_SEPARATOR}a.yml")));
    assert!(!keep("configs.txt"));
}

// --- interrupted overlays ---

#[tokio::test]
async fn a_journal_left_behind_playout_closed_half_way_puts_the_folder_back() {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(src.join("emu.exe"), "v2");
    put(src.join("added.dll"), "new");
    put(dst.join("emu.exe"), "v1");
    overlay_folder(&src, &dst, backup(&backup_dir))
        .await
        .unwrap();
    // Neither committed nor undone: as if PlayOut closed right after the swap.
    assert!(read(journal_of(&backup_dir)).contains("B\temu.exe"));
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::Restored
    );
    assert_eq!(read(dst.join("emu.exe")), "v1");
    assert_eq!(readdir(&dst), vec!["emu.exe".to_string()]);
    assert!(missing(&backup_dir));
    assert!(missing(journal_of(&backup_dir)));
}

#[tokio::test]
async fn a_committed_overlay_leaves_nothing_to_recover_and_a_backup_without_a_journal_is_just_deleted(
) {
    let (_tmp, dir) = setup();
    let src = dir.join("new");
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(src.join("emu.exe"), "v2");
    put(dst.join("emu.exe"), "v1");
    let o = overlay_folder(&src, &dst, backup(&backup_dir))
        .await
        .unwrap();
    o.commit().await.unwrap();
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::None
    );
    put(backup_dir.join("emu.exe"), "v1");
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::None
    );
    assert_eq!(read(dst.join("emu.exe")), "v2");
    assert!(missing(&backup_dir));
}

#[tokio::test]
async fn keeps_the_backup_and_journal_when_a_file_cannot_be_put_back() {
    let (_tmp, dir) = setup();
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(backup_dir.join("emu.exe"), "v1");
    // The installed path is now a folder (cannot be replaced by the old file).
    std::fs::create_dir_all(dst.join("emu.exe").join("inside")).unwrap();
    put(dst.join("emu.exe").join("inside").join("x"), "x");
    std::fs::write(journal_of(&backup_dir), "B\temu.exe\nC\temu.exe\n").unwrap();
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::Incomplete
    );
    assert_eq!(read(backup_dir.join("emu.exe")), "v1");
    // A new overlay refuses to start over it.
    put(dir.join("new").join("emu.exe"), "v3");
    let err = overlay_folder(dir.join("new"), &dst, backup(&backup_dir))
        .await
        .expect_err("an earlier overlay is in the way");
    assert!(
        err.to_string().contains("could not be undone"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn leaves_a_journal_it_cannot_read_and_its_backup_alone() {
    let (_tmp, dir) = setup();
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(backup_dir.join("emu.exe"), "v1");
    put(dst.join("emu.exe"), "v2");
    // A folder where the journal file should be: reading it fails with something other than "not there".
    std::fs::create_dir_all(journal_of(&backup_dir)).unwrap();
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::Incomplete
    );
    assert_eq!(read(backup_dir.join("emu.exe")), "v1");
}

#[tokio::test]
async fn ignores_a_last_journal_line_cut_short() {
    let (_tmp, dir) = setup();
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(dst.join("emu.exe"), "v1");
    std::fs::write(journal_of(&backup_dir), "C\temu.exe").unwrap();
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::Restored
    );
    assert_eq!(read(dst.join("emu.exe")), "v1");
}

#[tokio::test]
async fn ignores_journal_lines_that_point_outside_the_folder() {
    let (_tmp, dir) = setup();
    let dst = dir.join("Emu");
    let backup_dir = dir.join("backup");
    put(dir.join("outside.txt"), "keep me");
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(
        journal_of(&backup_dir),
        format!(
            "C\t..{MAIN_SEPARATOR}outside.txt\nC\t{}\n",
            dir.join("outside.txt").display()
        ),
    )
    .unwrap();
    assert_eq!(
        recover_overlay(&dst, &backup_dir).await,
        RecoverOverlayResult::Restored
    );
    assert_eq!(read(dir.join("outside.txt")), "keep me");
}
