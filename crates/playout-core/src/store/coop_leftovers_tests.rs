// Port of src/main/store/coop-leftovers.test.ts.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use serde_json::Value;

use super::coop_leftovers::{
    is_play_out_coop_instance_root, remove_coop_leftovers, windows_drive_roots, CoopLeftoversDeps,
    CoopLeftoversLog, TrashItem, COOP_INSTANCE_ROOT, COOP_LEFTOVERS_FLAG,
};

struct Fixture {
    _dir: tempfile::TempDir,
    user_data: PathBuf,
    drive_a: PathBuf,
    drive_b: PathBuf,
    warnings: Arc<AtomicUsize>,
    log: CoopLeftoversLog,
}

fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("playout-coop-left-")
        .tempdir()
        .unwrap();
    let user_data = dir.path().join("playout");
    let drive_a = dir.path().join("D");
    let drive_b = dir.path().join("E");
    fs::create_dir_all(&user_data).unwrap();
    fs::create_dir_all(&drive_a).unwrap();
    fs::create_dir_all(&drive_b).unwrap();
    let warnings = Arc::new(AtomicUsize::new(0));
    let counted = warnings.clone();
    let log = CoopLeftoversLog {
        info: Arc::new(|_| {}),
        warn: Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
        }),
    };
    Fixture {
        _dir: dir,
        user_data,
        drive_a,
        drive_b,
        warnings,
        log,
    }
}

/// A trashItem that counts its calls and does `action` with the path.
fn trash_item(
    calls: Arc<AtomicUsize>,
    action: impl Fn(PathBuf) -> anyhow::Result<()> + Send + Sync + 'static,
) -> TrashItem {
    let action = Arc::new(action);
    Arc::new(move |path| {
        calls.fetch_add(1, Ordering::SeqCst);
        let action = action.clone();
        Box::pin(async move { action(path) })
    })
}

#[tokio::test]
async fn moves_the_coop_folder_and_a_playout_made_instance_root_to_the_recycle_bin_once_then_sets_the_flag(
) {
    let f = fixture();
    fs::create_dir_all(f.user_data.join("coop").join("archive")).unwrap();
    fs::write(f.user_data.join("coop").join("handlers.json"), "{}").unwrap();
    fs::create_dir_all(
        f.drive_a
            .join(COOP_INSTANCE_ROOT)
            .join("Borderlands2")
            .join("Instance0"),
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let deps = CoopLeftoversDeps {
        user_data: f.user_data.clone(),
        trash_item: trash_item(calls.clone(), |path| {
            fs::remove_dir_all(path)?;
            Ok(())
        }),
        drive_roots: vec![f.drive_a.clone(), f.drive_b.clone()],
        log: f.log.clone(),
    };
    let first = remove_coop_leftovers(deps.clone()).await;
    assert_eq!(
        first.trashed,
        vec![f.user_data.join("coop"), f.drive_a.join(COOP_INSTANCE_ROOT)]
    );
    assert!(first.failed.is_empty());
    let flag: Value =
        serde_json::from_str(&fs::read_to_string(f.user_data.join(COOP_LEFTOVERS_FLAG)).unwrap())
            .unwrap();
    assert_eq!(flag["trashed"].as_array().unwrap().len(), 2);

    // A coop folder made again later (it never is) is left alone: the cleanup ran once.
    fs::create_dir_all(f.user_data.join("coop")).unwrap();
    let second = remove_coop_leftovers(deps).await;
    assert!(second.already_done);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(f.user_data.join("coop").is_dir());
}

#[tokio::test]
async fn leaves_a_playout_co_op_folder_that_holds_anything_else() {
    let f = fixture();
    fs::create_dir_all(
        f.drive_a
            .join(COOP_INSTANCE_ROOT)
            .join("Game")
            .join("Instance1"),
    )
    .unwrap();
    fs::write(f.drive_a.join(COOP_INSTANCE_ROOT).join("notes.txt"), "mine").unwrap();
    fs::create_dir_all(
        f.drive_b
            .join(COOP_INSTANCE_ROOT)
            .join("Game")
            .join("Saves"),
    )
    .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let result = remove_coop_leftovers(CoopLeftoversDeps {
        user_data: f.user_data.clone(),
        trash_item: trash_item(calls.clone(), |_| Ok(())),
        drive_roots: vec![f.drive_a.clone(), f.drive_b.clone()],
        log: f.log.clone(),
    })
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        result.kept,
        vec![
            f.drive_a.join(COOP_INSTANCE_ROOT),
            f.drive_b.join(COOP_INSTANCE_ROOT)
        ]
    );
    // Nothing failed: done.
    assert!(f.user_data.join(COOP_LEFTOVERS_FLAG).is_file());
}

#[tokio::test]
async fn tries_again_on_the_next_start_when_the_move_fails_without_setting_the_flag() {
    let f = fixture();
    fs::create_dir_all(f.user_data.join("coop")).unwrap();
    let result = remove_coop_leftovers(CoopLeftoversDeps {
        user_data: f.user_data.clone(),
        trash_item: trash_item(Arc::new(AtomicUsize::new(0)), |_| {
            Err(anyhow::anyhow!("in use"))
        }),
        drive_roots: Vec::new(),
        log: f.log.clone(),
    })
    .await;
    assert_eq!(result.failed, vec![f.user_data.join("coop")]);
    assert!(!f.user_data.join(COOP_LEFTOVERS_FLAG).exists());
    assert!(f.warnings.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn sets_the_flag_when_there_is_nothing_to_move() {
    let f = fixture();
    let calls = Arc::new(AtomicUsize::new(0));
    let result = remove_coop_leftovers(CoopLeftoversDeps {
        user_data: f.user_data.clone(),
        trash_item: trash_item(calls.clone(), |_| Ok(())),
        drive_roots: vec![f.drive_a.clone()],
        log: f.log.clone(),
    })
    .await;
    assert!(result.trashed.is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(f.user_data.join(COOP_LEFTOVERS_FLAG).is_file());
}

#[tokio::test]
async fn recognises_an_emptied_instance_root_and_rejects_a_file_in_place_of_a_game_folder() {
    let f = fixture();
    let root = f.drive_a.join(COOP_INSTANCE_ROOT);
    fs::create_dir_all(&root).unwrap();
    assert!(is_play_out_coop_instance_root(&root).await);
    fs::write(root.join("x.dll"), "").unwrap();
    assert!(!is_play_out_coop_instance_root(&root).await);
    assert!(!is_play_out_coop_instance_root(&f.drive_b.join("missing")).await);
}

#[tokio::test]
async fn lists_no_drives_outside_windows() {
    assert!(windows_drive_roots(Some("linux")).await.is_empty());
}
