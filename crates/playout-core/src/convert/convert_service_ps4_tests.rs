// Port of src/main/convert/convert-service.ps4.test.ts.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use playout_shared::convert::{
    convert_pair, ConvertBuiltIn, ConvertItem, ConvertItemState, ConvertRequest,
};

use super::convert_service::ConvertUnpackPs4;
use super::convert_service_tests::{join, read_dir_sorted, request, wait_for, Harness, Options};
use super::ps4_pkg::{AbortError, UnpackOptions, UnpackProgress, UnpackResult};
use super::test_helpers::{build_fake_pkg, FakePkgFile, FakePkgOptions};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-convert-ps4-")
        .tempdir()
        .expect("a temporary folder")
}

fn game() -> Vec<FakePkgFile> {
    vec![
        FakePkgFile {
            path: "eboot.bin".into(),
            data: b"the game".to_vec(),
        },
        FakePkgFile {
            path: "Media/big.dat".into(),
            data: vec![9_u8; 0x24000],
        },
    ]
}

fn ps4_request(paths: &[&str]) -> ConvertRequest {
    request("ps4", "ps4-pkg-folder", false, paths)
}

fn setup(dir: &Path, unpack_ps4: Option<ConvertUnpackPs4>) -> Harness {
    Harness::new(
        dir,
        Options {
            rom_extensions: Some(Arc::new(|_: &str| Some(vec![".bin".to_string()]))),
            unpack_ps4,
            ..Options::default()
        },
    )
}

// --- PS4 package to game folder ---

#[test]
fn is_offered_for_playstation_4_one_way_without_a_converter() {
    let pair = convert_pair("ps4", "ps4-pkg-folder").expect("the pair");
    assert_eq!(pair.left.exts, vec![".pkg".to_string()]);
    assert_eq!(pair.right.folder, Some(true));
    assert!(pair.backward.is_none());
    assert_eq!(pair.forward.built_in, Some(ConvertBuiltIn::Ps4pkg));
}

#[tokio::test]
async fn unpacks_next_to_the_package_with_playout_itself_keeps_the_package_and_rescans() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game - [US] [1.00].pkg"]);
    tokio::fs::write(
        &pkg,
        build_fake_pkg(FakePkgOptions {
            files: game(),
            entries: Some([(0x1000, b"sfo".to_vec())].into_iter().collect()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let t = setup(dir, None);
    t.service
        .start(ps4_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    let out = join(dir, &["Game - [US] [1.00]"]);
    assert_eq!(
        done.items,
        vec![ConvertItem {
            path: pkg.clone(),
            state: ConvertItemState::Done,
            detail: Some("→ Game - [US] [1.00] (3 files) (the package is kept)".to_string()),
            output: Some(out.clone()),
            progress: None,
        }]
    );
    assert_eq!(
        tokio::fs::read_to_string(Path::new(&out).join("eboot.bin"))
            .await
            .unwrap(),
        "the game"
    );
    assert_eq!(
        tokio::fs::read_to_string(Path::new(&out).join("sce_sys").join("param.sfo"))
            .await
            .unwrap(),
        "sfo"
    );
    assert_eq!(t.ensures.load(Ordering::SeqCst), 0);
    assert_eq!(t.runs.load(Ordering::SeqCst), 0);
    assert!(t.trashed.lock().is_empty());
    assert_eq!(t.rescans.load(Ordering::SeqCst), 1);
    assert_eq!(done.tool, None);
    assert_eq!(done.error, None);
}

#[tokio::test]
async fn leaves_a_folder_of_that_name_alone() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(
        &pkg,
        build_fake_pkg(FakePkgOptions {
            files: game(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    tokio::fs::create_dir(dir.join("Game")).await.unwrap();
    tokio::fs::write(dir.join("Game").join("mine.txt"), "keep")
        .await
        .unwrap();
    let t = setup(dir, None);
    t.service
        .start(ps4_request(&[&pkg]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Skipped);
    assert_eq!(
        done.items[0].detail.as_deref(),
        Some("already unpacked: Game is there")
    );
    assert_eq!(read_dir_sorted(dir.join("Game")), vec!["mine.txt"]);
}

#[tokio::test]
async fn says_why_a_package_cannot_be_unpacked_and_goes_on_with_the_next() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let retail = join(dir, &["Retail.pkg"]);
    tokio::fs::write(
        &retail,
        build_fake_pkg(FakePkgOptions {
            files: game(),
            retail: Some(true),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let next = join(dir, &["Next.pkg"]);
    tokio::fs::write(
        &next,
        build_fake_pkg(FakePkgOptions {
            files: game(),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let t = setup(dir, None);
    t.service
        .start(ps4_request(&[&retail, &next]))
        .await
        .expect("a started run");
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Failed);
    assert!(
        done.items[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("retail package")),
        "{:?}",
        done.items[0].detail
    );
    assert_eq!(done.items[1].state, ConvertItemState::Done);
    assert!(tokio::fs::metadata(dir.join("Retail")).await.is_err());
}

#[tokio::test]
async fn shows_progress_says_a_stop_or_failure_and_never_removes_a_folder_it_did_not_make() {
    let tmp = temp_dir();
    let dir = tmp.path();
    let pkg = join(dir, &["Game.pkg"]);
    tokio::fs::write(&pkg, "stand-in").await.unwrap();
    let t = setup(
        dir,
        Some(Arc::new(
            |_pkg: PathBuf, _out_dir: PathBuf, options: UnpackOptions| {
                async move {
                    if let Some(on_progress) = &options.on_progress {
                        on_progress(UnpackProgress {
                            done: 50,
                            total: 100,
                        });
                    }
                    match &options.signal {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending().await,
                    }
                    Err::<UnpackResult, anyhow::Error>(AbortError.into())
                }
                .boxed()
            },
        )),
    );
    t.service
        .start(ps4_request(&[&pkg]))
        .await
        .expect("a started run");
    wait_for("the progress", Duration::from_secs(10), || {
        t.last()
            .and_then(|s| s.items.first().and_then(|i| i.progress))
            == Some(0.5)
    })
    .await;
    drop(t.service.stop());
    let done = t.finished().await;
    assert_eq!(done.items[0].state, ConvertItemState::Stopped);
    assert_eq!(done.items[0].progress, None);

    // A folder of that name made by someone else while unpacking: the unpack fails, the folder stays.
    let failing = setup(
        dir,
        Some(Arc::new(
            |_pkg: PathBuf, out_dir: PathBuf, _options: UnpackOptions| {
                async move {
                    tokio::fs::create_dir(&out_dir).await?;
                    tokio::fs::write(out_dir.join("theirs.txt"), "theirs").await?;
                    Err::<UnpackResult, anyhow::Error>(anyhow::anyhow!("disk full"))
                }
                .boxed()
            },
        )),
    );
    failing
        .service
        .start(ps4_request(&[&pkg]))
        .await
        .expect("a started run");
    let failed = failing.finished().await;
    assert_eq!(failed.items[0].state, ConvertItemState::Failed);
    assert_eq!(
        failed.items[0].detail.as_deref(),
        Some("could not be unpacked: disk full")
    );
    assert_eq!(
        tokio::fs::read_to_string(dir.join("Game").join("theirs.txt"))
            .await
            .unwrap(),
        "theirs"
    );
}
