// Port of src/main/emulation/emulation-move-regressions.test.ts.
//
// Regressions found by the 2026-11 verification of the Emulation folder move: a rename that could not go back, a
// PlayOut closed mid-move, links lost or made unreadable, merges deleting a different save, errors after the switch,
// and a move started while startup recovery ran.
//
// PORT-NOTE: `vi.mock('../i18n', () => ({ tMain: (key) => key }))` has no counterpart: where the TypeScript compared
// a message with its translation key, these compare it with `t_main(key)`. `vi.spyOn(fs, ...)` is
// `emulation_move::fs_hooks::install(...)`, and `vi.restoreAllMocks()` the drop of its guard (or `restore()`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::json;

use super::emulation_move::fs_hooks::{self, FsHooks, FsHooksGuard};
use super::emulation_move::{
    move_emulation_folder, relink_tree, staging_dir, utimes, LinkKind, MoveCancelled,
    MoveFolderMode, MoveFolderOptions, MoveOutcome, MoveProgressTick, WarnFn,
};
use super::emulation_move_service::{EmulationMoveService, EmulationMoveServiceDeps, JOURNAL_FILE};
use super::emulation_move_tests::support::*;
use crate::i18n::t_main;
use playout_shared::emulation_move::{
    EmulationMoveMode, EmulationMoveRequest, EmulationMoveRequestKind, EmulationMoveResult,
};

/// The service over `settings` (only the data folder is refused here), its deps changed by `extra`.
fn service_with(
    dir: &Path,
    settings: &Arc<TestSettings>,
    extra: impl FnOnce(&mut EmulationMoveServiceDeps),
) -> Arc<EmulationMoveService> {
    let mut deps = service_deps(dir, settings.clone(), false);
    extra(&mut deps);
    service(deps)
}

async fn fill(root: &Path) {
    mkdirs(root.join("saves")).await;
    write(root.join("saves").join("card.mcd"), "MYSAVE").await;
}

fn merge() -> MoveFolderOptions {
    MoveFolderOptions {
        mode: MoveFolderMode::Merge,
        commit: commit_ok(),
        ..Default::default()
    }
}

fn whole() -> MoveFolderOptions {
    MoveFolderOptions {
        mode: MoveFolderMode::Move,
        commit: commit_ok(),
        ..Default::default()
    }
}

fn quiet() -> Option<WarnFn> {
    Some(Arc::new(|_message: &str| {}))
}

fn plain(renamed: bool, left_in_old: i64, kept_older: i64) -> MoveOutcome {
    MoveOutcome {
        renamed,
        left_in_old,
        kept_older,
        cleanup_unfinished: None,
    }
}

fn result(dir: &Path, moved: bool, left_in_old: i64, kept_older: i64) -> EmulationMoveResult {
    EmulationMoveResult {
        dir: text(dir),
        moved,
        left_in_old,
        kept_older,
    }
}

/// Runs `work` (a call the TypeScript left unawaited: `void svc.start(...)`) until `done()` holds, then lets go of
/// it: the process "dies" there.
async fn drive_until<F: Future>(work: F, done: impl Fn() -> bool) {
    tokio::pin!(work);
    for _ in 0..3000 {
        if done() {
            return;
        }
        tokio::select! {
            _ = &mut work => return,
            _ = pause(10) => {}
        }
    }
}

/// `vi.spyOn(fs, 'symlink')`: `fails(target, path)` says which links cannot be made (EPERM), the others are made.
fn symlink_failing(
    fails: impl Fn(&Path, &Path) -> bool + Send + Sync + 'static,
    error: fn() -> std::io::Error,
) -> FsHooksGuard {
    fs_hooks::install(FsHooks {
        symlink: Some(Arc::new(
            move |target: PathBuf,
                  path: PathBuf,
                  kind: LinkKind|
                  -> BoxFuture<'static, std::io::Result<()>> {
                let refused = fails(&target, &path);
                async move {
                    if refused {
                        return Err(error());
                    }
                    fs_hooks::real_symlink(&target, &path, kind).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    })
}

/// `vi.spyOn(fs, 'rename')`: `fails(from, to)` says which renames fail with `error()`, the others happen.
fn rename_failing(
    fails: impl Fn(&Path, &Path) -> bool + Send + Sync + 'static,
    error: fn() -> std::io::Error,
) -> FsHooksGuard {
    fs_hooks::install(FsHooks {
        rename: Some(Arc::new(
            move |from: PathBuf, to: PathBuf| -> BoxFuture<'static, std::io::Result<()>> {
                let refused = fails(&from, &to);
                async move {
                    if refused {
                        return Err(error());
                    }
                    fs_hooks::real_rename(&from, &to).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    })
}

/// `vi.spyOn(fs, 'writeFile')`: `fails(path, data)` says which writes fail (EBUSY), the others happen.
fn write_failing(fails: impl Fn(&Path, &str) -> bool + Send + Sync + 'static) -> FsHooksGuard {
    fs_hooks::install(FsHooks {
        write_file: Some(Arc::new(
            move |path: PathBuf, data: Vec<u8>| -> BoxFuture<'static, std::io::Result<()>> {
                let refused = fails(&path, &String::from_utf8_lossy(&data));
                async move {
                    if refused {
                        return Err(busy_error());
                    }
                    fs_hooks::real_write_file(&path, &data).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    })
}

fn ends_with(path: &Path, suffix: &str) -> bool {
    path.to_string_lossy().ends_with(suffix)
}

fn request(picked: &Path) -> EmulationMoveRequest {
    EmulationMoveRequest {
        kind: EmulationMoveRequestKind::Choose,
        picked: Some(text(picked)),
    }
}

// describe('same drive (rename)')

#[tokio::test]
async fn the_switch_fails_and_the_folder_cannot_be_renamed_back_the_setting_follows_the_files() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    fill(&from).await;
    let settings = settings_with(&from);
    let busy_calls = Arc::new(AtomicUsize::new(0));
    let old = from.clone();
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(plain_rename());
        deps.busy = busy_fn(move || {
            let call = busy_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let from = old.clone();
            async move {
                if call == 1 {
                    return None; // the plan
                }
                // A game started in the race and wrote its save at the old path (the rename back now fails).
                mkdirs(from.join("saves")).await;
                write(from.join("saves").join("new.srm"), "X").await;
                Some("busy.game".to_string())
            }
        });
    });
    let moved = svc
        .start(&text(&to), EmulationMoveMode::Move)
        .await
        .unwrap();
    assert_eq!(moved, result(&to, true, 1, 0));
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert_eq!(read_text(to.join("saves").join("card.mcd")).await, "MYSAVE");
    assert_eq!(read_text(from.join("saves").join("new.srm")).await, "X");
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn settings_json_cannot_be_written_and_the_rename_back_fails_the_files_stay_reachable() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    fill(&from).await;
    let settings = settings_saving(&from, false);
    let renames = Arc::new(AtomicUsize::new(0));
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(rename_fn(move |a, b| {
            let call = renames.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if call == 2 {
                    return Err(busy_error());
                }
                fs_hooks::rename(&a, &b).await
            }
        }));
    });
    // The original cause is reported, the setting names where every file is, and the journal stays.
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Move).await);
    assert!(
        message.contains(&t_main("mainEmulationMove.saveFailed", None)),
        "{message}"
    );
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert_eq!(read_text(to.join("saves").join("card.mcd")).await, "MYSAVE");
    assert_eq!(journal_json(dir).await["phase"], "renamed");
}

#[tokio::test]
async fn playout_closed_between_the_rename_and_the_switch_the_next_start_switches_to_the_moved_folder(
) {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    fill(&from).await;
    let settings = settings_with(&from);
    let busy_calls = Arc::new(AtomicUsize::new(0));
    let at_commit: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let (seen, root) = (at_commit.clone(), dir.to_path_buf());
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(plain_rename());
        deps.busy = busy_fn(move || {
            let call = busy_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let (seen, root) = (seen.clone(), root.clone());
            async move {
                if call == 2 {
                    let journal = journal_text(&root).await;
                    *seen.lock() = journal;
                    return never().await; // the process dies here
                }
                None
            }
        });
    });
    let target = text(&to);
    drive_until(svc.start(&target, EmulationMoveMode::Move), || {
        !at_commit.lock().is_empty()
    })
    .await;
    let record: serde_json::Value = serde_json::from_str(&at_commit.lock()).unwrap();
    assert_eq!(record["from"], text(&from));
    assert_eq!(record["to"], text(&to));
    assert_eq!(record["phase"], "renamed");
    let (after, after_calls) = switch_recording();
    let restarted = service_with(dir, &settings, |deps| deps.after_switch = Some(after));
    restarted.recover().await.unwrap();
    assert_eq!(restarted.current(), to);
    assert_eq!(read_text(to.join("saves").join("card.mcd")).await, "MYSAVE");
    assert!(after_calls.lock().contains(&(from.clone(), to.clone())));
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn a_file_link_into_the_folder_stays_a_readable_file_link() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    mkdirs(from.join("bios")).await;
    mkdirs(from.join("roms")).await;
    write(from.join("bios").join("scph1001.bin"), "BIOSDATA").await;
    file_link(
        from.join("bios").join("scph1001.bin"),
        from.join("roms").join("scph1001.bin"),
    )
    .await;
    move_emulation_folder(&from, &to, whole()).await.unwrap();
    let link = to.join("roms").join("scph1001.bin");
    assert!(is_link(&link).await);
    assert_eq!(read_text(&link).await, "BIOSDATA");
    assert_eq!(names(to.join("roms")).await, ["scph1001.bin"]);
}

#[tokio::test]
async fn a_link_that_cannot_be_pointed_at_the_new_place_never_removed_and_the_move_is_put_back() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    mkdirs(from.join("bios")).await;
    write(from.join("bios").join("b.bin"), "B").await;
    junction(from.join("bios"), from.join("bios-link")).await;
    let hooks = symlink_failing(|_, _| true, eperm_error);
    let (commit, calls) = commit_counting();
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Move,
                commit,
                warn: quiet(),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("could not be pointed"), "{message}");
    drop(hooks);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!exists(&to).await);
    assert!(is_link(from.join("bios-link")).await);
    assert_eq!(read_text(from.join("bios-link").join("b.bin")).await, "B");
}

// describe('links on another drive and in merges')

#[tokio::test]
async fn other_drive_a_link_that_cannot_be_made_at_the_new_place_stays_in_the_old_folder() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let ext = dir.join("ExternalSaves");
    mkdirs(from.join("saves")).await;
    mkdirs(&ext).await;
    write(ext.join("game.srm"), "SAVE").await;
    write(from.join("saves").join("x.srm"), "X").await;
    file_link(ext.join("game.srm"), from.join("saves").join("game.srm")).await;
    let hooks = symlink_failing(
        |_, path| path.to_string_lossy().contains("playout-new"),
        eperm_error,
    );
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            commit: commit_ok(),
            rename: Some(exdev()),
            warn: quiet(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    drop(hooks);
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read_text(from.join("saves").join("game.srm")).await, "SAVE");
    assert_eq!(read_text(to.join("saves").join("x.srm")).await, "X");
}

#[tokio::test]
async fn merge_an_old_link_is_kept_when_the_new_place_has_another_entry_of_that_name() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    let ext = dir.join("D_Saves");
    mkdirs(&ext).await;
    write(ext.join("only-here.sav"), "PRECIOUS").await;
    mkdirs(&from).await;
    junction(&ext, from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(to.join("saves").join("other.sav"), "O").await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out.left_in_old, 1);
    assert_eq!(
        read_text(from.join("saves").join("only-here.sav")).await,
        "PRECIOUS"
    );
}

#[tokio::test]
async fn merge_an_old_link_that_the_new_place_already_has_same_target_goes() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    let ext = dir.join("D_Saves");
    mkdirs(&ext).await;
    mkdirs(&from).await;
    mkdirs(&to).await;
    junction(&ext, from.join("saves")).await;
    junction(&ext, to.join("saves")).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out.left_in_old, 0);
    assert!(!exists(from.join("saves")).await);
}

#[tokio::test]
async fn merge_an_old_link_is_kept_when_it_cannot_be_made_at_the_new_place() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    let ext = dir.join("D_Saves");
    mkdirs(&ext).await;
    write(ext.join("only-here.sav"), "PRECIOUS").await;
    mkdirs(&from).await;
    junction(&ext, from.join("saves")).await;
    mkdirs(&to).await;
    write(to.join("marker"), "m").await;
    let target = text(&to);
    let hooks = symlink_failing(
        move |_, path| path.to_string_lossy().starts_with(&target),
        eperm_error,
    );
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            warn: quiet(),
            ..merge()
        },
    )
    .await
    .unwrap();
    drop(hooks);
    assert_eq!(out.left_in_old, 1);
    assert!(is_link(from.join("saves")).await);
}

// describe('merge files')

/// `Date.UTC(2025, 5, 1, 12, 0, 0) / 1000`.
const JUNE: f64 = 1_748_779_200.0;

#[tokio::test]
async fn a_different_save_of_the_same_size_within_2_s_is_not_the_same_file() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("D").join("Emulation");
    mkdirs(from.join("saves").join("snes")).await;
    mkdirs(to.join("saves").join("snes")).await;
    let theirs = from.join("saves").join("snes").join("Zelda.srm");
    let ours = to.join("saves").join("snes").join("Zelda.srm");
    write(&theirs, vec![0xaa_u8; 8192]).await;
    set_time(&theirs, JUNE + 1.5).await;
    write(&ours, vec![0x11_u8; 8192]).await;
    set_time(&ours, JUNE).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out.kept_older, 1);
    assert_eq!(tokio::fs::read(&ours).await.unwrap()[0], 0xaa);
    let kept = to.join("saves").join("snes").join("Zelda.srm.playout-old");
    assert_eq!(tokio::fs::read(&kept).await.unwrap()[0], 0x11);
}

#[tokio::test]
async fn the_same_bytes_within_2_s_still_count_as_the_same_file() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("D").join("Emulation");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(from.join("saves").join("a.srm"), "SAME").await;
    set_time(from.join("saves").join("a.srm"), JUNE + 1.0).await;
    write(to.join("saves").join("a.srm"), "SAME").await;
    set_time(to.join("saves").join("a.srm"), JUNE).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out, plain(false, 0, 0));
    assert_eq!(names(to.join("saves")).await, ["a.srm"]);
}

#[tokio::test]
async fn undo_putting_the_older_file_back_fails_the_file_stays_under_its_own_name() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(to.join("saves").join("game.srm"), "TARGETS-OWN").await;
    set_time(to.join("saves").join("game.srm"), 1000.0).await;
    write(from.join("saves").join("game.srm"), "NEWER").await;
    let rename = rename_fn(|a, b| async move {
        if ends_with(&a, ".playout-old") {
            return Err(busy_error());
        }
        fs_hooks::rename(&a, &b).await
    });
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Merge,
                rename: Some(rename),
                warn: quiet(),
                commit: commit_failing("busy: a game started"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("busy"), "{message}");
    assert_eq!(
        names(to.join("saves")).await,
        ["game.srm", "game.srm.playout-old"]
    );
    assert_eq!(
        read_text(to.join("saves").join("game.srm.playout-old")).await,
        "TARGETS-OWN"
    );
    assert_eq!(
        read_text(from.join("saves").join("game.srm")).await,
        "NEWER"
    );
}

#[tokio::test]
async fn undo_puts_the_older_file_back_over_the_new_copy() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("Target");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(to.join("saves").join("game.srm"), "TARGETS-OWN").await;
    set_time(to.join("saves").join("game.srm"), 1000.0).await;
    write(from.join("saves").join("game.srm"), "NEWER").await;
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Merge,
                commit: commit_failing("busy"),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("busy"), "{message}");
    assert_eq!(names(to.join("saves")).await, ["game.srm"]);
    assert_eq!(
        read_text(to.join("saves").join("game.srm")).await,
        "TARGETS-OWN"
    );
}

// describe('recovery and errors after the switch')

#[tokio::test]
async fn a_merge_cut_short_while_replacing_a_file_puts_the_file_back_under_its_name() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(from.join("saves").join("game.srm"), "NEWER").await;
    write(to.join("saves").join("game.srm.playout-old"), "TARGETS-OWN").await;
    write(to.join("saves").join("game.srm.playout-new"), "NEWER").await;
    // An older merge's kept file (its own file stands beside it): left alone.
    write(to.join("saves").join("kept.srm"), "K2").await;
    write(to.join("saves").join("kept.srm.playout-old"), "K1").await;
    journal(
        dir,
        json!({ "from": text(&from), "to": text(&to), "mode": "merge", "phase": "merging" }),
    )
    .await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        names(to.join("saves")).await,
        ["game.srm", "kept.srm", "kept.srm.playout-old"]
    );
    assert_eq!(
        read_text(to.join("saves").join("game.srm")).await,
        "TARGETS-OWN"
    );
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn a_copied_move_is_not_switched_to_when_the_old_folder_got_a_newer_save_meanwhile() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    mkdirs(from.join("saves")).await;
    mkdirs(to.join("saves")).await;
    write(to.join("saves").join("card.mcd"), "SAVE-OLD").await;
    set_time(to.join("saves").join("card.mcd"), OLD).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 8 }
        }),
    )
    .await;
    // Played while PlayOut was closed: a save of the same size, newer.
    write(from.join("saves").join("card.mcd"), "SAVE-NEW").await;
    set_time(from.join("saves").join("card.mcd"), OLD + 3600.0).await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    let in_use = settings.emulation_dir().unwrap();
    assert_eq!(in_use, from);
    assert_eq!(
        read_text(in_use.join("saves").join("card.mcd")).await,
        "SAVE-NEW"
    );
    assert!(!exists(&to).await);
}

#[tokio::test]
async fn a_copied_move_whose_old_folder_is_unchanged_is_switched_to_with_what_follows_a_switch() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    for root in [&from, &to] {
        mkdirs(root.join("saves")).await;
        write(root.join("saves").join("card.mcd"), "SAVE-OLD").await;
        set_time(root.join("saves").join("card.mcd"), OLD).await;
    }
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 8 }
        }),
    )
    .await;
    let settings = settings_with(&from);
    let (after, after_calls) = switch_recording();
    service_with(dir, &settings, |deps| deps.after_switch = Some(after))
        .recover()
        .await
        .unwrap();
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert!(after_calls.lock().contains(&(from.clone(), to.clone())));
    assert!(!exists(from.join("saves").join("card.mcd")).await);
}

#[tokio::test]
async fn other_drive_the_journal_cannot_be_written_after_the_switch_the_move_still_succeeds() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    mkdirs(from.join("saves")).await;
    write(from.join("saves").join("a.srm"), "A").await;
    let settings = settings_with(&from);
    let (after, after_calls) = switch_recording();
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(exdev_for(&from));
        // The journal file becomes unwritable right when the switch happens (an antivirus lock).
        deps.before_switch = Some(switch_fn(|| async {
            std::mem::forget(write_failing(|path, _| {
                path.to_string_lossy().contains(JOURNAL_FILE)
            }));
            Ok(())
        }));
        deps.after_switch = Some(after);
    });
    let moved = svc.start(&text(&to), EmulationMoveMode::Move).await;
    fs_hooks::restore();
    assert_eq!(moved.unwrap(), result(&to, true, 0, 0));
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert_eq!(after_calls.lock().len(), 1);
    assert!(!exists(&from).await);
    assert_eq!(read_text(to.join("saves").join("a.srm")).await, "A");
}

#[tokio::test]
async fn other_drive_the_copied_journal_cannot_be_written_the_copy_goes_nothing_switched() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    mkdirs(from.join("saves")).await;
    write(from.join("saves").join("a.srm"), "A").await;
    let settings = settings_with(&from);
    let hooks = write_failing(|path, data| {
        path.to_string_lossy().contains(JOURNAL_FILE) && data.contains("\"copied\"")
    });
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(exdev_for(&from));
    });
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Move).await);
    assert!(message.contains("EBUSY"), "{message}");
    drop(hooks);
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert!(!exists(&to).await);
    assert_eq!(read_text(from.join("saves").join("a.srm")).await, "A");
}

#[tokio::test]
async fn a_move_started_while_startup_recovery_runs_waits_for_it_nothing_lost_on_either_side() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    for s in 0..10 {
        mkdirs(from.join("saves").join(format!("sys{s}"))).await;
        for f in 0..10 {
            write(
                from.join("saves")
                    .join(format!("sys{s}"))
                    .join(format!("g{f}.srm")),
                format!("save {s}/{f}"),
            )
            .await;
        }
    }
    // What an interrupted roll-back left of an earlier copy at `to`, with a big folder its removal walks first.
    for s in 0..10 {
        mkdirs(to.join("saves").join(format!("sys{s}"))).await;
        for f in 0..3 {
            write(
                to.join("saves")
                    .join(format!("sys{s}"))
                    .join(format!("g{f}.srm")),
                format!("save {s}/{f}"),
            )
            .await;
        }
    }
    mkdirs(to.join("cache")).await;
    for i in 0..500 {
        write(to.join("cache").join(format!("c{i}.bin")), "c").await;
    }
    journal(
        dir,
        json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "rolling-back" }),
    )
    .await;
    let settings = settings_with(&from);
    let svc = service_with(dir, &settings, |_| {});
    let recovery = svc.recover();
    assert!(svc.moving());
    let target = text(&to);
    let (moved, recovered) = tokio::join!(svc.start(&target, EmulationMoveMode::Merge), recovery);
    recovered.unwrap();
    assert!(!svc.moving());
    assert!(moved.unwrap().moved);
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    let mut lost = 0;
    for s in 0..10 {
        for f in 0..10 {
            let name = Path::new("saves")
                .join(format!("sys{s}"))
                .join(format!("g{f}.srm"));
            let a = exists(from.join(&name)).await;
            let b = exists(to.join(&name)).await;
            if !a && !b {
                lost += 1;
            }
        }
    }
    assert_eq!(lost, 0);
}

#[tokio::test]
async fn the_offer_waits_for_recovery() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    journal(
        dir,
        json!({
            "from": text(dir.join("a")), "to": text(dir.join("b")), "mode": "move", "phase": "copying"
        }),
    )
    .await;
    let svc = service_with(dir, &settings_with(dir.join("a")), |_| {});
    let recovered = AtomicBool::new(false);
    let started = svc.recover();
    let recovery = async {
        started.await.unwrap();
        recovered.store(true, Ordering::SeqCst);
    };
    let offer = async {
        svc.offer().await;
        assert!(recovered.load(Ordering::SeqCst));
    };
    tokio::join!(recovery, offer);
    svc.idle().await;
    assert!(!svc.moving());
}

// Round 2 of the verification: merges and recovery taking a different save for the copy (equal size and time, or
// within FAT's 2 s step), a link left only under its temporary name, a merge cut short after a replacement, and a
// recovery deleting a copy that was in use.
// describe('round 2')

const T: f64 = 1_700_000_000.0;

#[tokio::test]
async fn merge_a_different_save_of_the_same_size_and_the_very_same_time_is_not_the_same_file() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(from.join("saves").join("game.srm"), "SAVE-FROM-PC-A", T).await;
    put(to.join("saves").join("game.srm"), "SAVE-FROM-PC-B", T).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    // Neither is newer: the new place keeps its own, the old one stays in the old folder.
    assert_eq!(out.left_in_old, 1);
    assert_eq!(out.kept_older, 0);
    assert_eq!(
        read(from.join("saves").join("game.srm")).await.as_deref(),
        Some("SAVE-FROM-PC-A")
    );
    assert_eq!(
        read(to.join("saves").join("game.srm")).await.as_deref(),
        Some("SAVE-FROM-PC-B")
    );
}

#[tokio::test]
async fn merge_the_same_bytes_at_the_same_time_still_count_as_the_same_file() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(from.join("saves").join("game.srm"), "SAME", T).await;
    put(to.join("saves").join("game.srm"), "SAME", T).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out.left_in_old, 0);
    assert_eq!(out.kept_older, 0);
    assert!(!exists(from.join("saves").join("game.srm")).await);
}

#[tokio::test]
async fn recovery_copied_an_old_save_written_again_same_size_1_5_s_after_its_copy_is_kept() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(to.join("saves").join("a.srm"), "AAAA", T).await;
    put(from.join("saves").join("a.srm"), "BBBB", T + 1.5).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 4 }
        }),
    )
    .await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(
        read(from.join("saves").join("a.srm")).await.as_deref(),
        Some("BBBB")
    );
}

#[tokio::test]
async fn recovery_copied_a_copy_within_2_s_holding_the_same_bytes_is_still_switched_to() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(to.join("saves").join("a.srm"), "AAAA", T).await; // a FAT drive rounds the copy's time
    put(from.join("saves").join("a.srm"), "AAAA", T + 1.0).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 4 }
        }),
    )
    .await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(settings.emulation_dir(), Some(to.clone()));
    assert!(!exists(from.join("saves").join("a.srm")).await);
}

#[tokio::test]
async fn recovery_cleaning_an_old_save_written_again_within_2_s_of_its_copy_is_kept() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(to.join("saves").join("a.srm"), "AAAA", T).await;
    put(from.join("saves").join("a.srm"), "BBBB", T + 1.0).await;
    journal(
        dir,
        json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "cleaning" }),
    )
    .await;
    service_with(dir, &settings_with(&to), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        read(from.join("saves").join("a.srm")).await.as_deref(),
        Some("BBBB")
    );
    assert_eq!(
        read(to.join("saves").join("a.srm")).await.as_deref(),
        Some("AAAA")
    );
}

#[tokio::test]
async fn recovery_copied_whose_settings_json_could_not_be_written_saves_made_in_the_copy_are_never_deleted(
) {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(from.join("saves").join("a.srm"), "AAAA", T).await;
    put(to.join("saves").join("a.srm"), "AAAA", T).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 4 }
        }),
    )
    .await;
    // Session 1: the copy is switched to in memory only (settings.json not written).
    let first = settings_saving(&from, false);
    service_with(dir, &first, |_| {}).recover().await.unwrap();
    assert_eq!(first.emulation_dir(), Some(to.clone()));
    let record = journal_json(dir).await;
    assert_eq!(record["phase"], "copied");
    assert_eq!(record["adopted"], true);
    put(
        to.join("saves").join("b.srm"),
        "NEW-SAVE-ONLY-HERE",
        T + 3600.0,
    )
    .await;
    // Next start: settings.json still names the old folder.
    let second = settings_with(&from);
    service_with(dir, &second, |_| {}).recover().await.unwrap();
    assert_eq!(second.emulation_dir(), Some(to.clone()));
    assert_eq!(
        read(to.join("saves").join("b.srm")).await.as_deref(),
        Some("NEW-SAVE-ONLY-HERE")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn recovery_copied_not_switched_to_only_exact_copies_go_other_files_of_the_new_place_stay() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(from.join("saves").join("a.srm"), "AAAA", T).await;
    put(to.join("saves").join("a.srm"), "AAAA", T).await;
    put(to.join("saves").join("b.srm"), "ONLY-HERE", T).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 1, "bytes": 4 }
        }),
    )
    .await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(names(to.join("saves")).await, ["b.srm"]);
    assert_eq!(
        read(from.join("saves").join("a.srm")).await.as_deref(),
        Some("AAAA")
    );
}

#[tokio::test]
async fn a_relink_cut_short_between_its_two_renames_the_next_walk_puts_the_link_back_under_its_name(
) {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(to.join("bios").join("scph.bin"), "BIOS", T).await;
    mkdirs(to.join("storage").join("savedata")).await;
    mkdirs(to.join("roms").join("psx")).await;
    mkdirs(to.join("saves")).await;
    // File link: cut short after the old one was renamed aside (both temporary names stand).
    let link = to.join("roms").join("psx").join("scph.bin");
    file_link(
        from.join("bios").join("scph.bin"),
        format!("{}.playout-link-old", text(&link)),
    )
    .await;
    file_link(
        to.join("bios").join("scph.bin"),
        format!("{}.playout-link", text(&link)),
    )
    .await;
    // Junction: an older build removed the old one first and stopped before the rename (only the new one stands).
    let rpcs3 = to.join("saves").join("rpcs3");
    junction(
        to.join("storage").join("savedata"),
        format!("{}.playout-link", text(&rpcs3)),
    )
    .await;
    relink_tree(&to, &from, &to, None, None).await.unwrap();
    assert_eq!(names(to.join("roms").join("psx")).await, ["scph.bin"]);
    assert_eq!(read_text(&link).await, "BIOS");
    assert!(is_link(&rpcs3).await);
    assert_eq!(names(to.join("saves")).await, ["rpcs3"]);
}

#[tokio::test]
async fn a_relink_whose_final_rename_fails_keeps_the_old_link_under_its_own_name() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    put(to.join("storage").join("x.dat"), "X", T).await;
    junction(from.join("storage"), to.join("link")).await;
    let hooks = rename_failing(|a, _| ends_with(a, ".playout-link"), busy_error);
    let message = failure(relink_tree(&to, &from, &to, quiet(), Some(true)).await);
    assert!(message.contains("could not"), "{message}");
    drop(hooks);
    assert_eq!(names(&to).await, ["link", "storage"]);
    assert!(is_link(to.join("link")).await);
}

#[tokio::test]
async fn a_merge_cut_short_after_replacing_a_file_recovery_puts_the_new_place_s_own_file_back() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(from.join("saves").join("b.srm"), "SAVE-B-src", T + 500.0).await;
    put(to.join("saves").join("b.srm"), "B-tgt-old", T).await;
    let busy_calls = Arc::new(AtomicUsize::new(0));
    let at_commit: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let (seen, root) = (at_commit.clone(), dir.to_path_buf());
    let svc = service_with(dir, &settings_with(&from), |deps| {
        deps.busy = busy_fn(move || {
            let call = busy_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let (seen, root) = (seen.clone(), root.clone());
            async move {
                if call == 2 {
                    let journal = journal_text(&root).await;
                    *seen.lock() = journal;
                    return never().await; // the process dies here
                }
                None
            }
        });
    });
    let target = text(&to);
    drive_until(svc.start(&target, EmulationMoveMode::Merge), || {
        !at_commit.lock().is_empty()
    })
    .await;
    let record: serde_json::Value = serde_json::from_str(&at_commit.lock()).unwrap();
    assert_eq!(record["phase"], "merging");
    assert_eq!(
        record["replaced"][0]["path"],
        text(to.join("saves").join("b.srm"))
    );
    assert_eq!(record["replaced"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        read(to.join("saves").join("b.srm")).await.as_deref(),
        Some("SAVE-B-src")
    );
    service_with(dir, &settings_with(&from), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(names(to.join("saves")).await, ["b.srm"]);
    assert_eq!(
        read(to.join("saves").join("b.srm")).await.as_deref(),
        Some("B-tgt-old")
    );
    assert_eq!(
        read(from.join("saves").join("b.srm")).await.as_deref(),
        Some("SAVE-B-src")
    );
    assert_eq!(journal_text(dir).await, "none");
}

// describe('round 3')

/// `fs.chmod(path, 0o444)`.
async fn make_read_only(path: &Path) {
    let mut permissions = tokio::fs::metadata(path).await.unwrap().permissions();
    permissions.set_readonly(true);
    tokio::fs::set_permissions(path, permissions).await.unwrap();
}

/// A save the old folder holds read-only, newer than the target's own: the merge replaces the target's.
async fn read_only_merge_fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(from.join("saves").join("a.srm"), "NEWER", T + 100.0).await;
    put(to.join("saves").join("a.srm"), "TARGET-OWN", T).await;
    make_read_only(&from.join("saves").join("a.srm")).await;
    (from, to)
}

/// `busy: async () => (++busyCalls > 1 ? 'busy.game' : null)`.
fn busy_after_the_plan() -> BusyFn {
    let calls = Arc::new(AtomicUsize::new(0));
    busy_fn(move || {
        let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
        async move { (call > 1).then(|| "busy.game".to_string()) }
    })
}

#[tokio::test]
async fn merge_undone_over_a_read_only_copy_the_target_keeps_its_own_save_under_its_name() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let (from, to) = read_only_merge_fixture(dir).await;
    let settings = settings_with(&from);
    let svc = service_with(dir, &settings, |deps| deps.busy = busy_after_the_plan());
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Merge).await);
    assert!(message.contains("busy.game"), "{message}");
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(names(to.join("saves")).await, ["a.srm"]);
    assert_eq!(
        read(to.join("saves").join("a.srm")).await.as_deref(),
        Some("TARGET-OWN")
    );
    assert_eq!(
        read(from.join("saves").join("a.srm")).await.as_deref(),
        Some("NEWER")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn merge_undo_that_cannot_put_a_file_back_keeps_the_journal_and_the_next_start_does() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let (from, to) = read_only_merge_fixture(dir).await;
    let settings = settings_with(&from);
    let svc = service_with(dir, &settings, |deps| {
        deps.busy = busy_after_the_plan();
        deps.rename = Some(rename_fn(|a, b| async move {
            if ends_with(&a, ".playout-old") {
                return Err(busy_error()); // the undo's rename back
            }
            fs_hooks::rename(&a, &b).await
        }));
    });
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Merge).await);
    assert!(message.contains("busy.game"), "{message}");
    let record = journal_json(dir).await;
    assert_eq!(record["phase"], "merging");
    assert_eq!(record["replaced"].as_array().map(Vec::len), Some(1));
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(names(to.join("saves")).await, ["a.srm"]);
    assert_eq!(
        read(to.join("saves").join("a.srm")).await.as_deref(),
        Some("TARGET-OWN")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn merge_cut_short_after_replacing_with_a_read_only_copy_recovery_puts_the_target_save_back()
{
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let (from, to) = read_only_merge_fixture(dir).await;
    let busy_calls = Arc::new(AtomicUsize::new(0));
    let calls = busy_calls.clone();
    let svc = service_with(dir, &settings_with(&from), |deps| {
        // The process dies at the switch.
        deps.busy = busy_fn(move || {
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                if call > 1 {
                    return never().await;
                }
                None
            }
        });
    });
    let target = text(&to);
    drive_until(svc.start(&target, EmulationMoveMode::Merge), || {
        busy_calls.load(Ordering::SeqCst) >= 2
    })
    .await;
    assert_eq!(
        read(to.join("saves").join("a.srm")).await.as_deref(),
        Some("NEWER")
    );
    service_with(dir, &settings_with(&from), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(names(to.join("saves")).await, ["a.srm"]);
    assert_eq!(
        read(to.join("saves").join("a.srm")).await.as_deref(),
        Some("TARGET-OWN")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn recovery_one_backup_that_cannot_be_put_back_does_not_stop_the_others_journal_kept() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    for n in ["x", "y"] {
        put(
            to.join("saves").join(format!("{n}.srm")),
            &format!("{n}-NEW"),
            T + 9.0,
        )
        .await;
        put(
            to.join("saves").join(format!("{n}.srm.playout-old")),
            &format!("{n}-OWN"),
            T,
        )
        .await;
    }
    let replaced: Vec<serde_json::Value> = ["x", "y"]
        .iter()
        .map(|n| {
            json!({
                "path": text(to.join("saves").join(format!("{n}.srm"))),
                "backup": text(to.join("saves").join(format!("{n}.srm.playout-old"))),
            })
        })
        .collect();
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "merge", "phase": "merging",
            "replaced": replaced
        }),
    )
    .await;
    let hooks = rename_failing(|a, _| ends_with(a, "y.srm.playout-old"), eperm_error);
    service_with(dir, &settings_with(&from), |_| {})
        .recover()
        .await
        .unwrap();
    drop(hooks);
    assert_eq!(
        read(to.join("saves").join("x.srm")).await.as_deref(),
        Some("x-OWN")
    );
    assert_eq!(
        read(to.join("saves").join("y.srm.playout-old"))
            .await
            .as_deref(),
        Some("y-OWN")
    );
    assert_eq!(journal_json(dir).await["phase"], "merging");
    service_with(dir, &settings_with(&from), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        read(to.join("saves").join("y.srm")).await.as_deref(),
        Some("y-OWN")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn a_playout_killed_while_the_journal_is_written_leaves_the_previous_record_merge_put_back() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    for n in ["x", "y"] {
        put(
            from.join("saves").join(format!("{n}.srm")),
            &format!("{n}-NEWER"),
            T + 100.0,
        )
        .await;
        put(
            to.join("saves").join(format!("{n}.srm")),
            &format!("{n}-OWN"),
            T,
        )
        .await;
    }
    let killed = Arc::new(AtomicBool::new(false));
    let dead = killed.clone();
    let hooks = fs_hooks::install(FsHooks {
        write_file: Some(Arc::new(
            move |path: PathBuf, data: Vec<u8>| -> BoxFuture<'static, std::io::Result<()>> {
                let dead = dead.clone();
                async move {
                    if dead.load(Ordering::SeqCst) {
                        return never().await;
                    }
                    let record = String::from_utf8_lossy(&data).into_owned();
                    if path.to_string_lossy().contains(JOURNAL_FILE)
                        && record.split("\"backup\"").count() == 3
                    {
                        // Truncated, then the process is gone.
                        fs_hooks::real_write_file(&path, b"").await?;
                        dead.store(true, Ordering::SeqCst);
                        return never().await;
                    }
                    fs_hooks::real_write_file(&path, &data).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    });
    let svc = service_with(dir, &settings_with(&from), |_| {});
    let target = text(&to);
    drive_until(svc.start(&target, EmulationMoveMode::Merge), || {
        killed.load(Ordering::SeqCst)
    })
    .await;
    drop(hooks);
    let record = journal_json(dir).await;
    assert_eq!(record["phase"], "merging");
    assert_eq!(record["replaced"].as_array().map(Vec::len), Some(1));
    service_with(dir, &settings_with(&from), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        read(to.join("saves").join("x.srm")).await.as_deref(),
        Some("x-OWN")
    );
    assert_eq!(
        read(to.join("saves").join("y.srm")).await.as_deref(),
        Some("y-OWN")
    );
    assert_eq!(names(to.join("saves")).await, ["x.srm", "y.srm"]);
}

#[tokio::test]
async fn a_journal_that_cannot_be_read_is_kept_aside_and_nothing_is_touched() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    mkdirs(dir.join("appdata")).await;
    write(journal_path(dir), "{\"from\": \"C:").await;
    service_with(dir, &settings_with(dir.join("Old")), |_| {})
        .recover()
        .await
        .unwrap();
    assert!(
        exists(
            dir.join("appdata")
                .join(format!("{JOURNAL_FILE}.unreadable"))
        )
        .await
    );
}

#[tokio::test]
async fn same_drive_switch_refused_a_link_not_pointed_back_the_journal_stays_and_the_next_start_points_it(
) {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(
        from.join("storage").join("savedata").join("s1.dat"),
        "PS3SAVE",
        T,
    )
    .await;
    mkdirs(from.join("saves")).await;
    junction(
        from.join("storage").join("savedata"),
        from.join("saves").join("rpcs3"),
    )
    .await;
    let settings = settings_with(&from);
    let busy_calls = Arc::new(AtomicUsize::new(0));
    let back = Arc::new(AtomicBool::new(false));
    let (armed, old) = (back.clone(), text(&from));
    let hooks = symlink_failing(
        move |target, _| {
            target.to_string_lossy().starts_with(&old) && armed.swap(false, Ordering::SeqCst)
        },
        || eio("symlink"),
    );
    let arm = back.clone();
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(plain_rename());
        deps.busy = busy_fn(move || {
            let call = busy_calls.fetch_add(1, Ordering::SeqCst) + 1;
            let arm = arm.clone();
            async move {
                if call == 1 {
                    return None;
                }
                arm.store(true, Ordering::SeqCst);
                Some("busy.game".to_string())
            }
        });
    });
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Move).await);
    assert!(message.contains("busy.game"), "{message}");
    drop(hooks);
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(journal_json(dir).await["phase"], "renamed");
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        read(from.join("saves").join("rpcs3").join("s1.dat"))
            .await
            .as_deref(),
        Some("PS3SAVE")
    );
    assert_eq!(journal_text(dir).await, "none");
}

#[tokio::test]
async fn relink_tree_a_folder_that_cannot_be_read_does_not_stop_the_other_links() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New");
    mkdirs(to.join("storage").join("savedata")).await;
    mkdirs(to.join("a")).await;
    mkdirs(to.join("z")).await;
    junction(
        from.join("storage").join("savedata"),
        to.join("z").join("link"),
    )
    .await;
    let unreadable = to.join("a");
    let hooks =
        fs_hooks::install(
            FsHooks {
                readdir:
                    Some(
                        Arc::new(
                            move |path: PathBuf| -> BoxFuture<
                                'static,
                                std::io::Result<Vec<std::ffi::OsString>>,
                            > {
                                let refused = path == unreadable;
                                async move {
                                    if refused {
                                        return Err(eio("readdir"));
                                    }
                                    fs_hooks::real_readdir(&path).await
                                }
                                .boxed()
                            },
                        ),
                    ),
                ..Default::default()
            },
        );
    let message = failure(relink_tree(&to, &from, &to, quiet(), Some(true)).await);
    assert!(message.contains("1 links"), "{message}");
    drop(hooks);
    assert!(readlink(to.join("z").join("link"))
        .await
        .contains(&text(to.join("storage").join("savedata"))));
}

/// `${kind} drive: a stat error never turns a file link into a junction (the BIOS stays readable)`.
async fn a_stat_error_never_turns_a_file_link_into_a_junction(other_drive: bool) {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    put(from.join("bios").join("scph.bin"), "BIOS", T).await;
    mkdirs(from.join("roms").join("psx")).await;
    let link = from.join("roms").join("psx").join("scph.bin");
    file_link(from.join("bios").join("scph.bin"), &link).await;
    let once = Arc::new(AtomicBool::new(true));
    let armed = once.clone();
    let pattern =
        Regex::new(r"psx[\\/]scph\.bin$|New[\\/]Emulation[\\/]bios[\\/]scph\.bin$").unwrap();
    let hooks =
        fs_hooks::install(
            FsHooks {
                stat:
                    Some(
                        Arc::new(
                            move |path: PathBuf| -> BoxFuture<
                                'static,
                                std::io::Result<crate::util::fs::Stats>,
                            > {
                                let refused = armed.load(Ordering::SeqCst)
                                    && pattern.is_match(&path.to_string_lossy())
                                    && armed.swap(false, Ordering::SeqCst);
                                async move {
                                    if refused {
                                        return Err(busy_error());
                                    }
                                    fs_hooks::real_stat(&path).await
                                }
                                .boxed()
                            },
                        ),
                    ),
                ..Default::default()
            },
        );
    let settings = settings_with(&from);
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(if other_drive { exdev() } else { plain_rename() });
    });
    let _ = svc.start(&text(&to), EmulationMoveMode::Move).await;
    drop(hooks);
    assert!(!once.load(Ordering::SeqCst));
    let in_use = settings.emulation_dir().unwrap();
    // Under the folder in use the link reads the BIOS, or (not made there) the old link still does.
    let here = read(in_use.join("roms").join("psx").join("scph.bin")).await;
    assert!(here.as_deref() == Some("BIOS") || read(&link).await.as_deref() == Some("BIOS"));
    if here.as_deref() != Some("BIOS") {
        assert!(!exists(in_use.join("roms").join("psx").join("scph.bin")).await);
    }
}

#[tokio::test]
async fn same_drive_a_stat_error_never_turns_a_file_link_into_a_junction_the_bios_stays_readable() {
    a_stat_error_never_turns_a_file_link_into_a_junction(false).await;
}

#[tokio::test]
async fn other_drive_a_stat_error_never_turns_a_file_link_into_a_junction_the_bios_stays_readable()
{
    a_stat_error_never_turns_a_file_link_into_a_junction(true).await;
}

#[tokio::test]
async fn merge_an_internal_link_that_cannot_be_made_at_the_new_place_keeps_what_it_points_at() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(
        from.join("storage").join("savedata").join("s1.dat"),
        "PS3SAVE",
        T,
    )
    .await;
    mkdirs(from.join("saves")).await;
    junction(
        from.join("storage").join("savedata"),
        from.join("saves").join("rpcs3"),
    )
    .await;
    put(to.join("other.txt"), "X", T).await;
    let target = text(&to);
    let hooks = symlink_failing(
        move |_, path| path.to_string_lossy().starts_with(&target),
        eperm_error,
    );
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    drop(hooks);
    assert!(out.left_in_old >= 2);
    assert_eq!(
        read(from.join("saves").join("rpcs3").join("s1.dat"))
            .await
            .as_deref(),
        Some("PS3SAVE")
    );
    assert_eq!(
        read(to.join("storage").join("savedata").join("s1.dat"))
            .await
            .as_deref(),
        Some("PS3SAVE")
    );
}

#[tokio::test]
async fn other_drive_an_internal_link_not_made_at_the_new_place_keeps_what_it_points_at() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    put(
        from.join("storage").join("savedata").join("s1.dat"),
        "PS3SAVE",
        T,
    )
    .await;
    mkdirs(from.join("saves")).await;
    junction(
        from.join("storage").join("savedata"),
        from.join("saves").join("rpcs3"),
    )
    .await;
    let hooks = symlink_failing(
        |_, path| path.to_string_lossy().contains("playout-new"),
        eperm_error,
    );
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            rename: Some(exdev()),
            ..whole()
        },
    )
    .await
    .unwrap();
    drop(hooks);
    assert!(out.left_in_old >= 2);
    assert_eq!(
        read(from.join("saves").join("rpcs3").join("s1.dat"))
            .await
            .as_deref(),
        Some("PS3SAVE")
    );
    assert_eq!(
        read(to.join("storage").join("savedata").join("s1.dat"))
            .await
            .as_deref(),
        Some("PS3SAVE")
    );
}

#[tokio::test]
async fn merge_an_error_while_picking_the_backup_name_leaves_no_playout_new_behind() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    put(from.join("saves").join("b.srm"), "NEWER", T + 100.0).await;
    put(to.join("saves").join("b.srm"), "OWN", T).await;
    let hooks = fs_hooks::install(FsHooks {
        lstat: Some(Arc::new(
            |path: PathBuf| -> BoxFuture<'static, std::io::Result<crate::util::fs::Stats>> {
                async move {
                    if ends_with(&path, "b.srm.playout-old") {
                        return Err(eio("lstat"));
                    }
                    fs_hooks::real_lstat(&path).await
                }
                .boxed()
            },
        )),
        ..Default::default()
    });
    let message = failure(move_emulation_folder(&from, &to, merge()).await);
    assert!(message.contains("EIO"), "{message}");
    drop(hooks);
    assert_eq!(names(to.join("saves")).await, ["b.srm"]);
    assert_eq!(
        read(to.join("saves").join("b.srm")).await.as_deref(),
        Some("OWN")
    );
}

/// Rewrites `path` in place right after PlayOut copied it: same size, the very same time (one clock tick).
fn rewrite_after_copy(path: &Path, text: &'static str) -> FsHooksGuard {
    let path = path.to_path_buf();
    let done = Arc::new(AtomicBool::new(false));
    fs_hooks::install(FsHooks {
        copy_file: Some(Arc::new(
            move |a: PathBuf, b: PathBuf| -> BoxFuture<'static, std::io::Result<()>> {
                let (path, done) = (path.clone(), done.clone());
                async move {
                    fs_hooks::real_copy_file(&a, &b).await?;
                    if !done.load(Ordering::SeqCst) && a == path {
                        done.store(true, Ordering::SeqCst);
                        let st = tokio::fs::metadata(&path).await?;
                        tokio::fs::write(&path, text).await?;
                        utimes(&path, st.accessed()?, st.modified()?).await?;
                    }
                    Ok(())
                }
                .boxed()
            },
        )),
        ..Default::default()
    })
}

/// `Math.floor(Date.now() / 1000)`.
fn now_secs() -> f64 {
    chrono::Utc::now().timestamp() as f64
}

#[tokio::test]
async fn other_drive_a_save_written_again_within_one_clock_tick_of_its_copy_is_never_deleted() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let card = from.join("saves").join("card.mcd");
    mkdirs(from.join("saves")).await;
    put(&card, "SAVE-2", now_secs()).await; // written right before the move
    let hooks = rewrite_after_copy(&card, "SAVE-3");
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            rename: Some(exdev()),
            ..whole()
        },
    )
    .await
    .unwrap();
    drop(hooks);
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read(&card).await.as_deref(), Some("SAVE-3"));
}

#[tokio::test]
async fn merge_a_save_written_again_within_one_clock_tick_of_its_copy_is_never_deleted() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    let card = from.join("saves").join("card.mcd");
    mkdirs(from.join("saves")).await;
    put(&card, "SAVE-2", now_secs()).await;
    put(to.join("other.txt"), "X", T).await;
    let hooks = rewrite_after_copy(&card, "SAVE-3");
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    drop(hooks);
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read(&card).await.as_deref(), Some("SAVE-3"));
}

#[tokio::test]
async fn an_old_file_the_copy_holds_as_it_is_still_goes_after_the_switch() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    put(from.join("roms").join("game.iso"), "ISO", T).await;
    write(from.join("saves.srm"), "FRESH-BUT-SAME").await; // fresh: its bytes are compared
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            rename: Some(exdev()),
            ..whole()
        },
    )
    .await
    .unwrap();
    assert_eq!(out.left_in_old, 0);
    assert!(!exists(&from).await);
}

#[tokio::test]
async fn recovery_an_equal_size_and_time_proves_a_copy_only_for_files_older_than_the_move() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    let now_ms = chrono::Utc::now().timestamp_millis();
    let now = now_ms as f64 / 1000.0;
    put(to.join("saves").join("card.mcd"), "SAVE-2", now).await;
    put(from.join("saves").join("card.mcd"), "SAVE-3", now).await;
    put(to.join("roms").join("game.iso"), "ISO", T).await;
    put(from.join("roms").join("game.iso"), "ISO", T).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "cleaning",
            "since": chrono::Utc::now().timestamp_millis() - 1000
        }),
    )
    .await;
    service_with(dir, &settings_with(&to), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(
        read(from.join("saves").join("card.mcd")).await.as_deref(),
        Some("SAVE-3")
    );
    assert!(!exists(from.join("roms").join("game.iso")).await);
}

#[tokio::test]
async fn an_app_writing_a_save_by_its_name_while_it_is_being_removed_the_new_save_is_never_deleted()
{
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let card = from.join("saves").join("card.mcd");
    put(&card, "SAVE-2", T).await;
    let written = card.clone();
    let hooks = fs_hooks::install(FsHooks {
        rename: Some(Arc::new(
            move |a: PathBuf, b: PathBuf| -> BoxFuture<'static, std::io::Result<()>> {
                let card = written.clone();
                async move {
                    fs_hooks::real_rename(&a, &b).await?;
                    // Right after PlayOut's last check, before its delete: a game writes card.mcd again.
                    if ends_with(&b, "card.mcd.playout-del") {
                        tokio::fs::write(&card, "SAVE-3").await?;
                    }
                    Ok(())
                }
                .boxed()
            },
        )),
        ..Default::default()
    });
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            rename: Some(exdev()),
            ..whole()
        },
    )
    .await
    .unwrap();
    drop(hooks);
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read(&card).await.as_deref(), Some("SAVE-3"));
    assert_eq!(names(from.join("saves")).await, ["card.mcd"]);
}

#[tokio::test]
async fn recovery_a_removal_cut_short_playout_del_goes_back_under_its_name_and_is_kept_when_newer()
{
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("New").join("Emulation");
    put(to.join("saves").join("a.srm"), "OLD", T).await;
    put(
        from.join("saves").join("a.srm.playout-del"),
        "NEWER",
        T + 60.0,
    )
    .await;
    put(to.join("saves").join("b.srm"), "B", T).await;
    put(from.join("saves").join("b.srm.playout-del"), "B", T).await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "cleaning",
            "since": chrono::Utc::now().timestamp_millis()
        }),
    )
    .await;
    service_with(dir, &settings_with(&to), |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(names(from.join("saves")).await, ["a.srm"]);
    assert_eq!(
        read(from.join("saves").join("a.srm")).await.as_deref(),
        Some("NEWER")
    );
}

#[tokio::test]
async fn names_of_250_characters_a_merge_replaces_them_and_a_same_drive_move_relinks_them() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old").join("Emulation");
    let to = dir.join("Target").join("Emulation");
    let long = format!("{}.srm", "L".repeat(246));
    put(from.join("saves").join(&long), "NEWER", T + 100.0).await;
    put(to.join("saves").join(&long), "OWN", T).await;
    let out = move_emulation_folder(&from, &to, merge()).await.unwrap();
    assert_eq!(out.kept_older, 1);
    assert_eq!(
        read(to.join("saves").join(&long)).await.as_deref(),
        Some("NEWER")
    );
    let listed = names(to.join("saves")).await;
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|n| n.encode_utf16().count() <= 255));

    let a = dir.join("A").join("Emulation");
    let b = dir.join("B").join("Emulation");
    let link = "J".repeat(250);
    put(a.join("storage").join("savedata").join("s.dat"), "S", T).await;
    junction(a.join("storage").join("savedata"), a.join(&link)).await;
    move_emulation_folder(
        &a,
        &b,
        MoveFolderOptions {
            rename: Some(plain_rename()),
            ..whole()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        read(b.join(&link).join("s.dat")).await.as_deref(),
        Some("S")
    );
    assert!(readlink(b.join(&link)).await.contains(&text(&b)));
}

#[tokio::test]
async fn an_emulation_folder_that_is_itself_a_link_is_refused_the_files_stay_where_it_points() {
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let real = dir.join("Real").join("Emulation");
    put(real.join("saves").join("a.srm"), "SAVE", T).await;
    let from = dir.join("Docs").join("Emulation");
    mkdirs(dir.join("Docs")).await;
    junction(&real, &from).await;
    let settings = settings_with(&from);
    let svc = service_with(dir, &settings, |_| {});
    for to in [
        dir.join("New").join("Emulation"),
        dir.join("Target").join("Emulation"),
    ] {
        let plan = svc.plan(request(&to)).await.unwrap();
        assert_eq!(
            plan.blocked,
            Some(t_main("mainEmulationMove.blocked.currentIsLink", None))
        );
    }
    put(
        dir.join("Target")
            .join("Emulation")
            .join("saves")
            .join("b.srm"),
        "B",
        T,
    )
    .await;
    assert!(svc
        .start(
            &text(dir.join("New").join("Emulation")),
            EmulationMoveMode::Move
        )
        .await
        .is_err());
    assert!(svc
        .start(
            &text(dir.join("Target").join("Emulation")),
            EmulationMoveMode::Merge
        )
        .await
        .is_err());
    let message =
        failure(move_emulation_folder(&from, dir.join("X").join("Emulation"), whole()).await);
    assert!(message.contains("is a link"), "{message}");
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert!(is_link(&from).await);
    assert_eq!(
        read(real.join("saves").join("a.srm")).await.as_deref(),
        Some("SAVE")
    );
    assert_eq!(
        read(
            dir.join("New")
                .join("Emulation")
                .join("saves")
                .join("a.srm")
        )
        .await,
        None
    );
}

/// Not in the TypeScript: Node's `lstat` follows a folder a volume is mounted on, Rust's std calls it a link (see
/// `fs_hooks::real_lstat`). The volume here does not exist, so following it finds nothing.
#[cfg(windows)]
#[tokio::test]
async fn a_folder_a_volume_is_mounted_on_is_followed_never_taken_for_a_link() {
    let tmp = temp("playout-move-regress-");
    let mount = tmp.path().join("mount");
    let volume = Path::new(r"\\?\Volume{00000000-0000-0000-0000-000000000001}\");
    fs_hooks::real_symlink(volume, &mount, LinkKind::Junction)
        .await
        .unwrap();
    // Made as meant: std sees a link whose target is the volume.
    assert!(std::fs::symlink_metadata(&mount)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(std::fs::read_link(&mount)
        .unwrap()
        .to_string_lossy()
        .starts_with(r"\\?\Volume{"));
    let err = fs_hooks::real_lstat(&mount).await.unwrap_err();
    assert_eq!(crate::util::fs::error_code(&err), "ENOENT");
    // An ordinary junction is still a link, also one whose target is gone.
    let gone = tmp.path().join("gone");
    fs_hooks::real_symlink(&tmp.path().join("nowhere"), &gone, LinkKind::Junction)
        .await
        .unwrap();
    assert!(fs_hooks::real_lstat(&gone)
        .await
        .unwrap()
        .file_type()
        .is_symlink());
    std::fs::remove_dir(&mount).unwrap();
}

/// Not in the TypeScript: a file above 32 MB is copied as a stream; a Cancel in the middle of it leaves nothing at the
/// new place (no write still holds the partial copy open), and the same move then goes through.
#[tokio::test]
async fn other_drive_a_cancel_in_the_middle_of_a_big_file_leaves_no_partial_copy() {
    const BIG: u64 = 33 * 1024 * 1024;
    let tmp = temp("playout-move-regress-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let iso = from.join("roms").join("game.iso");
    mkdirs(from.join("roms")).await;
    tokio::fs::File::create(&iso)
        .await
        .unwrap()
        .set_len(BIG)
        .await
        .unwrap();
    let abort = tokio_util::sync::CancellationToken::new();
    let signal = abort.clone();
    let err = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            signal: Some(abort),
            rename: Some(exdev()),
            on_progress: Some(Arc::new(move |tick: MoveProgressTick| {
                if tick.bytes_done > 0 {
                    signal.cancel();
                }
            })),
            ..whole()
        },
    )
    .await
    .unwrap_err();
    assert!(err.downcast_ref::<MoveCancelled>().is_some(), "{err}");
    assert!(!exists(staging_dir(&to)).await);
    assert!(!exists(&to).await);
    assert_eq!(std::fs::metadata(&iso).unwrap().len(), BIG);

    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            rename: Some(exdev()),
            ..whole()
        },
    )
    .await
    .unwrap();
    assert_eq!(out, plain(false, 0, 0));
    let copy = to.join("roms").join("game.iso");
    assert_eq!(std::fs::metadata(&copy).unwrap().len(), BIG);
    assert!(!exists(&from).await);
}

/// Not in the TypeScript: a drive that keeps no access time answers Windows' zero time for it. Node's utimes leaves
/// such a time as it is; Rust's std refuses it, which failed the whole move.
#[cfg(windows)]
#[tokio::test]
async fn a_file_time_the_drive_does_not_keep_is_left_as_it_is() {
    use std::time::{Duration, UNIX_EPOCH};

    let tmp = temp("playout-move-regress-");
    let file = tmp.path().join("a.srm");
    write(&file, "A").await;
    let none = UNIX_EPOCH - Duration::from_secs(11_644_473_600);
    let time = UNIX_EPOCH + Duration::from_secs_f64(T);
    utimes(&file, none, time).await.unwrap();
    assert_eq!(mtime_secs(&file).await, T);
    utimes(&file, none, none).await.unwrap();
    assert_eq!(mtime_secs(&file).await, T);
}

/// Not in the TypeScript: a junction to a network folder names it as Node's does (\??\UNC\server\share\), so it reads
/// back as that folder. Nothing here goes over the network.
#[cfg(windows)]
#[tokio::test]
async fn a_junction_to_a_network_folder_names_that_folder() {
    let tmp = temp("playout-move-regress-");
    let link = tmp.path().join("link");
    fs_hooks::real_symlink(
        Path::new(r"\\playout-no-server\share\saves"),
        &link,
        LinkKind::Junction,
    )
    .await
    .unwrap();
    let target = readlink(&link).await;
    let target = target.trim_end_matches('\\');
    assert!(
        target == r"\\playout-no-server\share\saves"
            || target == r"\\?\UNC\playout-no-server\share\saves",
        "{target}"
    );
    std::fs::remove_dir(&link).unwrap();
}
