// Port of src/main/convert/convert-service.ps5.test.ts.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::convert::{
    convert_pair, ConvertBuiltIn, ConvertItem, ConvertItemState, ConvertRequest,
};
use serde_json::json;

use super::convert_service::ConvertService;
use super::convert_service_tests::{
    helper_run, join, read_dir_sorted, request, wait_for, Harness, Options,
};
use super::xbox_helper::HelperRun;

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-ps5-")
        .tempdir()
        .expect("a temporary folder")
}

fn ps5_request(paths: &[&str]) -> ConvertRequest {
    request("ps5", "ps5-pkg-folder", false, paths)
}

async fn setup(dir: &Path, run_helper: HelperRun, with_helper: bool) -> Harness {
    let helper = dir.join("ps5pkg").join("PlayOutPs5Pkg.exe");
    if with_helper {
        tokio::fs::create_dir_all(dir.join("ps5pkg")).await.unwrap();
        tokio::fs::write(&helper, "exe").await.unwrap();
    }
    Harness::new(
        dir,
        Options {
            rom_extensions: Some(Arc::new(|_: &str| Some(vec![".pkg".to_string()]))),
            ps5_helper: Some(helper),
            run_helper: Some(run_helper),
            ..Options::default()
        },
    )
}

// --- PS5 package to game folder ---

#[test]
fn is_offered_for_playstation_5_one_way_run_by_the_ps5_package_helper() {
    let pair = convert_pair("ps5", "ps5-pkg-folder").expect("the pair");
    assert_eq!(pair.left.exts, vec![".pkg".to_string()]);
    assert_eq!(pair.right.folder, Some(true));
    assert!(pair.backward.is_none());
    assert_eq!(pair.forward.built_in, Some(ConvertBuiltIn::Ps5pkg));
}

#[tokio::test]
async fn unpacks_next_to_the_package_with_the_helper_keeps_the_package_and_needs_no_converter() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["PPSA01234-app.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    let out = join(dir, &["PPSA01234-app"]);
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let t = setup(
        dir,
        helper_run({
            let calls = calls.clone();
            let out = out.clone();
            move |args, on_line, _signal| {
                calls.lock().push(args);
                let out = out.clone();
                async move {
                    on_line(
                        &json!({ "type": "progress", "phase": "reading", "done": 0, "total": 0, "percent": 0 })
                            .to_string(),
                    );
                    on_line(
                        &json!({ "type": "progress", "done": 5, "total": 10, "percent": 50, "path": "eboot.bin" })
                            .to_string(),
                    );
                    tokio::fs::create_dir_all(Path::new(&out).join("sce_sys"))
                        .await
                        .unwrap();
                    on_line(
                        &json!({ "type": "done", "dest": out, "files": 12, "bytes": 10 })
                            .to_string(),
                    );
                    0
                }
                .boxed()
            }
        }),
        true,
    )
    .await;
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(
        *calls.lock(),
        vec![vec!["extract".to_string(), pkg.clone(), out.clone()]]
    );
    assert_eq!(
        done.items,
        vec![ConvertItem {
            path: pkg.clone(),
            state: ConvertItemState::Done,
            detail: Some("→ PPSA01234-app (12 files) (the package is kept)".to_string()),
            output: Some(out.clone()),
            progress: None,
        }]
    );
    assert_eq!(t.ensures.load(Ordering::SeqCst), 0);
    assert!(t.trashed.lock().is_empty());
    assert!(t
        .statuses
        .lock()
        .iter()
        .any(|s| s.items.first().and_then(|i| i.progress) == Some(0.5)));
}

#[tokio::test]
async fn shows_the_helpers_reason_for_a_retail_package() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Retail.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    let t = setup(
        dir,
        helper_run(|_args, on_line, _signal| {
            async move {
                on_line(
                    &json!({
                        "type": "error",
                        "code": "retail",
                        "message":
                            "This is a retail package: it is locked with Sony’s keys, so it cannot be unpacked."
                    })
                    .to_string(),
                );
                1
            }
            .boxed()
        }),
        true,
    )
    .await;
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("This is a retail package: it is locked with Sony’s keys, so it cannot be unpacked.")
    );
}

#[tokio::test]
async fn skips_a_package_whose_folder_is_already_there() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    tokio::fs::create_dir(dir.join("Game")).await.unwrap();
    let ran = Arc::new(AtomicUsize::new(0));
    let t = setup(
        dir,
        helper_run({
            let ran = ran.clone();
            move |_args, _on_line, _signal| {
                ran.fetch_add(1, Ordering::SeqCst);
                async { 0 }.boxed()
            }
        }),
        true,
    )
    .await;
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Skipped);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("already unpacked: Game is there")
    );
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stop_kills_the_helper_and_removes_the_staging_folder_it_left_never_an_older_one() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    tokio::fs::create_dir(dir.join("Game.extracting.old"))
        .await
        .unwrap();
    let staging = dir.join("Game.extracting.abc123");
    let t = setup(
        dir,
        helper_run({
            let staging = staging.clone();
            move |_args, on_line, signal| {
                let staging = staging.clone();
                async move {
                    tokio::fs::create_dir(&staging).await.unwrap();
                    on_line(
                        &json!({ "type": "progress", "done": 1, "total": 10, "percent": 10, "path": "x" })
                            .to_string(),
                    );
                    signal.cancelled().await;
                    1
                }
                .boxed()
            }
        }),
        true,
    )
    .await;
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    wait_for("the staging folder", Duration::from_secs(10), || {
        staging.exists()
    })
    .await;
    t.service.stop().await;
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Stopped);
    let left = read_dir_sorted(dir);
    assert!(left.contains(&"Game.extracting.old".to_string()));
    assert!(!left.contains(&"Game.extracting.abc123".to_string()));
    assert!(!left.contains(&"Game".to_string()));
}

#[tokio::test]
async fn keeps_a_result_the_helper_finished_just_before_a_stop() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    let out = join(dir, &["Game"]);
    let service: Arc<OnceLock<ConvertService>> = Arc::default();
    let t = setup(
        dir,
        helper_run({
            let service = service.clone();
            let out = out.clone();
            move |_args, on_line, _signal| {
                let service = service.clone();
                let out = out.clone();
                async move {
                    tokio::fs::create_dir(&out).await.unwrap();
                    on_line(
                        &json!({ "type": "done", "dest": out, "files": 3, "bytes": 3 }).to_string(),
                    );
                    drop(service.get().expect("the service").stop());
                    0
                }
                .boxed()
            }
        }),
        true,
    )
    .await;
    let _ = service.set(t.service.clone());
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Done);
    assert_eq!(done.items[0].output, Some(out));
}

#[tokio::test]
async fn says_the_helper_is_missing() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(&pkg, "pkg").await.unwrap();
    let t = setup(
        dir,
        helper_run(|_args, _on_line, _signal| async { 0 }.boxed()),
        false,
    )
    .await;
    t.service
        .start(ps5_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert!(
        done.items[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("PS5 package helper is missing")),
        "{:?}",
        done.items[0].detail
    );
}
