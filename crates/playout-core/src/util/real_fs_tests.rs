// The TypeScript ran these in Node and under Electron; the Electron-only tests of the asar-patched fs against the
// unpatched one have nothing to test in Rust: see notes/not-ported/core_util_1.md.
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::anyhow;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;

use crate::streaming::emulation_sync::files::real_inside;

use super::asar_fixture::{not_an_asar, tiny_asar};
use super::fs::error_code;
use super::real_fs::{
    create_write_stream, promises as real, remove_tree, remove_tree_with, rm, wait_for_removal,
    with_timeout, RmOptions, RM_TREE,
};

const FORCE: RmOptions = RmOptions {
    recursive: true,
    force: true,
    max_retries: 0,
    retry_delay: 0,
};

async fn write_stream(path: &std::path::Path, data: &[u8]) -> io::Result<()> {
    let mut stream = create_write_stream(path).await?;
    stream.write_all(data).await?;
    stream.flush().await
}

fn names(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

// withTimeout

#[tokio::test]
async fn passes_on_the_result_or_the_error_of_work_that_settles_in_time() {
    assert_eq!(
        with_timeout(async { Ok(7) }, 1000, || anyhow!("late"))
            .await
            .unwrap(),
        7
    );
    let err = with_timeout(async { Err::<i32, _>(anyhow!("boom")) }, 1000, || {
        anyhow!("late")
    })
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "boom");
}

#[tokio::test]
async fn fails_with_the_timeout_error_when_the_work_never_settles() {
    let err = with_timeout(futures::future::pending::<anyhow::Result<()>>(), 20, || {
        anyhow!("stuck")
    })
    .await
    .unwrap_err();
    assert_eq!(err.to_string(), "stuck");
}

// real-fs and app.asar files

#[tokio::test]
async fn writes_stats_and_removes_an_app_asar_like_any_file() {
    let dir = tempfile::Builder::new()
        .prefix("playout-realfs-")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    for (name, data) in [("valid", tiny_asar()), ("invalid", not_an_asar())] {
        let file = dir.join(name).join("resources").join("app.asar");
        real::create_dir_all(dir.join(name).join("resources"))
            .await
            .unwrap();
        write_stream(&file, &data).await.unwrap();
        let st = real::symlink_metadata(&file).await.unwrap();
        assert!(st.is_file());
        assert_eq!(st.len(), data.len() as u64);
        assert_eq!(real::read(&file).await.unwrap(), data);
        real::rename(dir.join(name), dir.join(format!("{name}-moved")))
            .await
            .unwrap();
        real::rm(dir.join(format!("{name}-moved")), FORCE)
            .await
            .unwrap();
    }
    assert_eq!(names(dir), Vec::<String>::new());
}

// removeTree

/// A removal of paths ending in `.stuck` that only ends when `release` is called.
#[derive(Clone)]
struct HeldRemovals {
    calls: Arc<Mutex<Vec<PathBuf>>>,
    released: watch::Sender<bool>,
}

impl HeldRemovals {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            released: watch::channel(false).0,
        }
    }

    fn release(&self) {
        self.released.send_replace(true);
    }

    fn rm(&self) -> impl FnOnce(PathBuf) -> BoxFuture<'static, io::Result<()>> {
        let calls = self.calls.clone();
        let mut released = self.released.subscribe();
        move |path: PathBuf| {
            calls.lock().push(path.clone());
            async move {
                if path.to_string_lossy().ends_with(".stuck") {
                    let _ = released.wait_for(|released| *released).await;
                }
                rm(path, RM_TREE).await
            }
            .boxed()
        }
    }

    fn calls_for(&self, path: &std::path::Path) -> usize {
        self.calls.lock().iter().filter(|p| *p == path).count()
    }
}

#[tokio::test]
async fn removes_a_folder_and_fails_naming_it_when_the_removal_does_not_end_in_time() {
    let dir = tempfile::Builder::new()
        .prefix("playout-rmtree-")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    real::create_dir_all(dir.join("a").join("b")).await.unwrap();
    remove_tree(dir.join("a"), 5000, || anyhow!("late"))
        .await
        .unwrap();
    assert_eq!(names(dir), Vec::<String>::new());
    let held = HeldRemovals::new();
    let stuck = dir.join("x.stuck");
    real::create_dir(&stuck).await.unwrap();
    let message = format!("stuck: {}", stuck.display());
    let err = remove_tree_with(&stuck, 20, || anyhow!(message.clone()), held.rm())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), message);
    held.release();
    remove_tree_with(&stuck, 5000, || anyhow!("late"), held.rm())
        .await
        .unwrap();
    assert!(!stuck.exists());
}

#[tokio::test]
async fn a_removal_that_panics_fails_and_is_not_waited_for_any_more() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    real::create_dir(&gone).await.unwrap();
    let broken = remove_tree_with(
        &gone,
        5000,
        || anyhow!("late"),
        |_| {
            Box::pin(std::future::poll_fn(
                |_| -> std::task::Poll<io::Result<()>> { panic!("broken removal") },
            ))
        },
    );
    let err = broken.await.unwrap_err();
    assert_ne!(err.to_string(), "late");
    wait_for_removal(&gone, 20, || anyhow!("busy"))
        .await
        .unwrap();
    remove_tree(&gone, 5000, || anyhow!("late")).await.unwrap();
    assert!(!gone.exists());
}

#[tokio::test]
async fn never_starts_a_second_removal_beside_one_still_running_and_wait_for_removal_waits_for_it()
{
    let dir = tempfile::Builder::new()
        .prefix("playout-rmtree-")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    let held = HeldRemovals::new();
    let stuck = dir.join("staging.stuck");
    real::create_dir_all(stuck.join("old")).await.unwrap();
    let err = remove_tree_with(&stuck, 20, || anyhow!("first"), held.rm())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "first");
    // A retry while the first removal still runs: it waits for that one (and times out again), no new rm.
    let err = remove_tree_with(&stuck, 20, || anyhow!("second"), held.rm())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "second");
    assert_eq!(held.calls_for(&stuck), 1);
    // Nothing may be put in it, or in a folder inside it, before that removal ends.
    let err = wait_for_removal(&stuck, 20, || anyhow!("busy"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "busy");
    let err = wait_for_removal(stuck.join("old").join("f"), 20, || anyhow!("busy"))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "busy");
    // A sibling whose name merely starts the same is not waited for.
    let sibling = PathBuf::from(format!("{}2", stuck.display()));
    wait_for_removal(&sibling, 20, || anyhow!("sibling"))
        .await
        .unwrap();
    held.release();
    wait_for_removal(&stuck, 5000, || anyhow!("late"))
        .await
        .unwrap();
    let err = real::metadata(&stuck).await.unwrap_err();
    assert_eq!(error_code(&err), "ENOENT");
    // Once it has ended, a new removal starts afresh.
    real::create_dir(&stuck).await.unwrap();
    remove_tree_with(&stuck, 5000, || anyhow!("late"), held.rm())
        .await
        .unwrap();
    assert_eq!(held.calls_for(&stuck), 2);
}

// PlayOut files and synced files (Electron only in the TypeScript, where the patched fs kept the archive open)

#[tokio::test]
async fn checks_a_synced_app_asar_without_keeping_it_open_its_folder_can_still_be_renamed() {
    let dir = tempfile::Builder::new()
        .prefix("playout-sync-asar-")
        .tempdir()
        .unwrap();
    let dir = dir.path();
    real::create_dir(dir.join("g")).await.unwrap();
    real::write(dir.join("g").join("app.asar"), tiny_asar())
        .await
        .unwrap();
    assert!(real_inside(dir, "g/app.asar").await);
    real::rename(dir.join("g"), dir.join("h")).await.unwrap();
}

// Not in the TypeScript tests: Node's rm, which the port had to write.

#[tokio::test]
async fn rm_removes_read_only_files_in_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let file = dir.join("d").join("e").join("f");
    std::fs::create_dir_all(dir.join("d").join("e")).unwrap();
    std::fs::write(&file, b"x").unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    rm(dir.join("d"), FORCE).await.unwrap();
    assert_eq!(names(dir), Vec::<String>::new());
}

#[tokio::test]
async fn rm_follows_nodes_options() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let none = RmOptions::default();
    let err = rm(dir.join("missing"), none).await.unwrap_err();
    assert_eq!(error_code(&err), "ENOENT");
    rm(dir.join("missing"), FORCE).await.unwrap();
    std::fs::create_dir_all(dir.join("d").join("e")).unwrap();
    std::fs::write(dir.join("d").join("e").join("f"), b"x").unwrap();
    let err = rm(dir.join("d"), none).await.unwrap_err();
    assert_eq!(error_code(&err), "EISDIR");
    rm(dir.join("d").join("e").join("f"), none).await.unwrap();
    rm(dir.join("d"), FORCE).await.unwrap();
    assert_eq!(names(dir), Vec::<String>::new());
}
