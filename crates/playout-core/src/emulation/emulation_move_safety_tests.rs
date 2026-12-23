// Port of src/main/emulation/emulation-move-safety.test.ts.
//
// Data safety of the Emulation folder move: writes during the copy, junctions into the new place, a commit that fails,
// and startup recovery of a move cut short.
//
// PORT-NOTE: `vi.mock('../i18n', () => ({ tMain: (key) => key }))` has no counterpart: where the TypeScript compared
// a message with its translation key, these compare it with `t_main(key)`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use parking_lot::Mutex;
use serde_json::json;

use super::emulation_move::{
    move_emulation_folder, MoveFolderMode, MoveFolderOptions, MovePhase, MoveProgressTick,
};
use super::emulation_move_service::{EmulationMoveService, EmulationMoveServiceDeps};
use super::emulation_move_tests::support::*;
use crate::i18n::t_main;
use playout_shared::emulation_move::{
    EmulationMoveMode, EmulationMoveRequest, EmulationMoveRequestKind,
};

async fn save_folder(root: &Path) -> PathBuf {
    let card = root.join("saves").join("card.mcd");
    mkdirs(root.join("saves")).await;
    write(&card, "OLDSAVE1").await;
    set_time(&card, OLD).await;
    write(root.join("saves").join("other.srm"), "other").await;
    card
}

/// `writeFileSync(path, text); utimesSync(path, secs, secs)`.
fn rewrite_sync(path: &Path, text: &str, secs: f64) {
    std::fs::write(path, text).expect("write");
    let time = UNIX_EPOCH + Duration::from_secs_f64(secs);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .expect("open");
    file.set_times(
        std::fs::FileTimes::new()
            .set_accessed(time)
            .set_modified(time),
    )
    .expect("utimes");
}

// describe('writes into the old folder during a move')

#[tokio::test]
async fn other_drive_a_save_rewritten_same_size_after_it_was_copied_is_copied_again_not_lost() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let card = save_folder(&from).await;
    let rewritten = Arc::new(AtomicBool::new(false));
    let (seen, card_seen) = (rewritten.clone(), card.clone());
    let current = text(Path::new("saves").join("card.mcd"));
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            commit: commit_ok(),
            rename: Some(exdev()),
            on_progress: Some(Arc::new(move |tick: MoveProgressTick| {
                if !seen.load(Ordering::SeqCst)
                    && tick.phase == MovePhase::Copying
                    && tick.current.as_deref() == Some(current.as_str())
                {
                    seen.store(true, Ordering::SeqCst);
                    // The emulator saves while the copy runs: same size, newer time.
                    rewrite_sync(&card_seen, "NEWSAVE2", NEW);
                }
            })),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(rewritten.load(Ordering::SeqCst));
    assert_eq!(out.left_in_old, 0);
    assert_eq!(
        read_text(to.join("saves").join("card.mcd")).await,
        "NEWSAVE2"
    );
    assert!(gone(&from).await);
}

#[tokio::test]
async fn other_drive_a_save_written_after_the_last_check_stays_in_the_old_folder_never_deleted() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let card = save_folder(&from).await;
    let card_seen = card.clone();
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Move,
            commit: commit_fn(move || {
                let card = card_seen.clone();
                async move {
                    write(&card, "NEWSAVE2").await;
                    set_time(&card, NEW).await;
                    Ok(())
                }
            }),
            rename: Some(exdev()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read_text(&card).await, "NEWSAVE2");
    // Everything else left the old folder.
    assert!(gone(from.join("saves").join("other.srm")).await);
}

#[tokio::test]
async fn merge_a_source_file_rewritten_after_it_was_copied_stays_in_the_old_folder() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("D").join("Emulation");
    let card = save_folder(&from).await;
    mkdirs(to.join("roms")).await;
    let card_seen = card.clone();
    let out = move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Merge,
            commit: commit_fn(move || {
                let card = card_seen.clone();
                async move {
                    write(&card, "NEWSAVE2").await;
                    set_time(&card, NEW).await;
                    Ok(())
                }
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(out.left_in_old, 1);
    assert_eq!(read_text(&card).await, "NEWSAVE2");
    assert_eq!(read_text(to.join("saves").join("other.srm")).await, "other");
    assert!(gone(from.join("saves").join("other.srm")).await);
}

// describe('junctions into the new place')

#[tokio::test]
async fn merge_never_copies_into_itself_a_folder_that_is_through_a_junction_the_new_place() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("a").join("Emulation");
    mkdirs(from.join("roms").join("Emulation")).await;
    write(from.join("roms").join("Emulation").join("x.txt"), "x").await;
    write(from.join("roms").join("game.sfc"), "rom").await;
    junction(from.join("roms"), dir.join("link")).await;
    // The new place, named through the junction: really from\roms\Emulation.
    let to = dir.join("link").join("Emulation");
    move_emulation_folder(
        &from,
        &to,
        MoveFolderOptions {
            mode: MoveFolderMode::Merge,
            commit: commit_ok(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // Finished, without Emulation\roms\Emulation\roms\... nesting.
    assert!(
        gone(
            from.join("roms")
                .join("Emulation")
                .join("roms")
                .join("Emulation")
        )
        .await
    );
    assert_eq!(
        read_text(from.join("roms").join("Emulation").join("x.txt")).await,
        "x"
    );
    assert_eq!(
        read_text(
            from.join("roms")
                .join("Emulation")
                .join("roms")
                .join("game.sfc")
        )
        .await,
        "rom"
    );
}

// describe('the move service: commit and recovery')

/// The service over `settings`, its deps changed by `extra`.
fn service_with(
    dir: &Path,
    settings: &Arc<TestSettings>,
    extra: impl FnOnce(&mut EmulationMoveServiceDeps),
) -> Arc<EmulationMoveService> {
    let mut deps = service_deps(dir, settings.clone(), true);
    extra(&mut deps);
    service(deps)
}

#[tokio::test]
async fn refuses_a_target_reached_through_a_junction_into_the_folder_in_use() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("a").join("Emulation");
    mkdirs(from.join("roms").join("Emulation")).await;
    write(from.join("roms").join("Emulation").join("x.txt"), "x").await;
    junction(from.join("roms"), dir.join("link")).await;
    let svc = service_with(dir, &settings_with(&from), |_| {});
    let plan = svc
        .plan(EmulationMoveRequest {
            kind: EmulationMoveRequestKind::Choose,
            picked: Some(text(dir.join("link").join("Emulation"))),
        })
        .await
        .unwrap();
    assert_eq!(
        plan.blocked,
        Some(t_main("mainEmulationMove.blocked.insideCurrent", None))
    );
    let message = failure(svc.start(&plan.to, EmulationMoveMode::Merge).await);
    assert!(
        message.contains(&t_main("mainEmulationMove.blocked.insideCurrent", None)),
        "{message}"
    );
    assert_eq!(names(from.join("roms").join("Emulation")).await, ["x.txt"]);
}

#[tokio::test]
async fn a_settings_file_that_cannot_be_written_nothing_moves_and_the_setting_stays() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    save_folder(&from).await;
    let settings = settings_saving(&from, false);
    let svc = service_with(dir, &settings, |deps| deps.rename = Some(exdev()));
    let to = dir.join("New").join("Emulation");
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Move).await);
    assert!(
        message.contains(&t_main("mainEmulationMove.saveFailed", None)),
        "{message}"
    );
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(
        read_text(from.join("saves").join("card.mcd")).await,
        "OLDSAVE1"
    );
    assert!(gone(&to).await);
}

#[tokio::test]
async fn checks_again_for_a_running_game_right_before_the_switch_and_rolls_back() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    save_folder(&from).await;
    let settings = settings_with(&from);
    let calls = Arc::new(AtomicUsize::new(0));
    let svc = service_with(dir, &settings, |deps| {
        deps.rename = Some(exdev());
        deps.busy = busy_fn(move || {
            let call = calls.fetch_add(1, Ordering::SeqCst) + 1;
            async move { (call > 1).then(|| "busy: a game started".to_string()) }
        });
    });
    let to = dir.join("New").join("Emulation");
    let message = failure(svc.start(&text(&to), EmulationMoveMode::Move).await);
    assert!(message.contains("busy: a game started"), "{message}");
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert_eq!(
        read_text(from.join("saves").join("card.mcd")).await,
        "OLDSAVE1"
    );
    assert!(gone(&to).await);
}

#[tokio::test]
async fn says_a_move_is_under_way_while_it_runs_launches_and_writers_wait() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    save_folder(&from).await;
    let seen: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
    let settings = settings_with(&from);
    let holder: Arc<OnceLock<Arc<EmulationMoveService>>> = Arc::new(OnceLock::new());
    let (seen_inside, holder_inside) = (seen.clone(), holder.clone());
    let svc = service_with(dir, &settings, |deps| {
        deps.before_switch = Some(switch_fn(move || {
            let (seen, holder) = (seen_inside.clone(), holder_inside.clone());
            async move {
                *seen.lock() = holder.get().map(|svc| svc.moving());
                Ok(())
            }
        }));
    });
    let _ = holder.set(svc.clone());
    assert!(!svc.moving());
    svc.start(
        &text(dir.join("New").join("Emulation")),
        EmulationMoveMode::Move,
    )
    .await
    .unwrap();
    assert_eq!(*seen.lock(), Some(true));
    assert!(!svc.moving());
}

#[tokio::test]
async fn records_rolling_back_before_removing_the_copy_of_a_failed_switch() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    save_folder(&from).await;
    let journal = Arc::new(PhaseJournal::default());
    let message = failure(
        move_emulation_folder(
            &from,
            &to,
            MoveFolderOptions {
                mode: MoveFolderMode::Move,
                rename: Some(exdev()),
                commit: commit_failing("no"),
                journal: Some(journal.clone()),
                ..Default::default()
            },
        )
        .await,
    );
    assert!(message.contains("no"), "{message}");
    let phases: Vec<&str> = journal.phases.lock().iter().map(|p| p.as_str()).collect();
    assert_eq!(phases, ["renamed", "copying", "copied", "rolling-back"]);
}

#[tokio::test]
async fn recovery_a_copied_move_whose_copy_is_not_whole_keeps_the_old_folder() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    save_folder(&from).await;
    mkdirs(to.join("saves")).await;
    // other.srm was already removed
    write(to.join("saves").join("card.mcd"), "OLDSAVE1").await;
    journal(
        dir,
        json!({
            "from": text(&from), "to": text(&to), "mode": "move", "phase": "copied",
            "copy": { "files": 2, "bytes": 13 }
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
        read_text(from.join("saves").join("card.mcd")).await,
        "OLDSAVE1"
    );
    assert_eq!(
        read_text(from.join("saves").join("other.srm")).await,
        "other"
    );
    assert!(gone(&to).await);
}

#[tokio::test]
async fn recovery_rolling_back_removes_the_copy_and_keeps_the_old_folder_in_use() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    save_folder(&from).await;
    mkdirs(to.join("saves")).await;
    journal(
        dir,
        json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "rolling-back" }),
    )
    .await;
    let settings = settings_with(&from);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(settings.emulation_dir(), Some(from.clone()));
    assert!(gone(&to).await);
    assert_eq!(
        read_text(from.join("saves").join("card.mcd")).await,
        "OLDSAVE1"
    );
}

#[tokio::test]
async fn recovery_cleaning_deletes_only_old_files_the_new_place_holds_as_they_are() {
    let tmp = temp("playout-move-safety-");
    let dir = tmp.path();
    let from = dir.join("Old");
    let to = dir.join("New").join("Emulation");
    let card = save_folder(&from).await;
    mkdirs(to.join("saves")).await;
    write(to.join("saves").join("other.srm"), "other").await;
    write(to.join("saves").join("card.mcd"), "OLDSAVE1").await;
    set_time(to.join("saves").join("card.mcd"), OLD).await;
    // Written after the copy: newer than the new place's.
    write(&card, "NEWSAVE2").await;
    set_time(&card, NEW).await;
    journal(
        dir,
        json!({ "from": text(&from), "to": text(&to), "mode": "move", "phase": "cleaning" }),
    )
    .await;
    let settings = settings_with(&to);
    service_with(dir, &settings, |_| {})
        .recover()
        .await
        .unwrap();
    assert_eq!(read_text(&card).await, "NEWSAVE2");
    assert!(gone(from.join("saves").join("other.srm")).await);
}
