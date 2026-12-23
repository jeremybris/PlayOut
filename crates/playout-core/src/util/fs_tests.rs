// renameRetry renames through a seam (`RenameRetryOptions::rename`): what the TypeScript tests spied on.
use std::io;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;

use super::fs::{
    error_code, io_error_from_code, is_missing, is_missing_folder, list_dir, read_json,
    rename_retry, system_time_ms, walk, RenameFn, RenameRetryOptions, SleepFn, WalkOptions,
};

fn busy(code: &str) -> io::Error {
    io_error_from_code(code)
}

/// A rename that fails with each of `codes` in turn (the last one for ever; `None` succeeds), counting its calls.
fn rename_failing(codes: Vec<Option<&'static str>>) -> (RenameFn, Arc<Mutex<usize>>) {
    let calls = Arc::new(Mutex::new(0usize));
    let counter = calls.clone();
    let rename: RenameFn = Arc::new(
        move |_from: &Path, _to: &Path| -> BoxFuture<'static, io::Result<()>> {
            let mut n = counter.lock();
            let code = codes[(*n).min(codes.len() - 1)];
            *n += 1;
            async move {
                match code {
                    Some(code) => Err(busy(code)),
                    None => Ok(()),
                }
            }
            .boxed()
        },
    );
    (rename, calls)
}

fn recording_sleep() -> (SleepFn, Arc<Mutex<Vec<u64>>>) {
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let record = sleeps.clone();
    let sleep: SleepFn = Arc::new(move |ms: u64| -> BoxFuture<'static, ()> {
        record.lock().push(ms);
        async {}.boxed()
    });
    (sleep, sleeps)
}

#[tokio::test]
async fn rides_out_a_short_antivirus_lock_on_windows() {
    let (rename, calls) = rename_failing(vec![Some("EPERM"), Some("EBUSY"), None]);
    let (sleep, sleeps) = recording_sleep();
    rename_retry(
        "a",
        "b",
        RenameRetryOptions {
            platform: Some("win32".into()),
            sleep: Some(sleep),
            rename: Some(rename),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(*calls.lock(), 3);
    assert_eq!(*sleeps.lock(), vec![100, 200]);
}

#[tokio::test]
async fn throws_other_errors_other_platforms_and_a_lock_that_does_not_end() {
    let (rename, _) = rename_failing(vec![Some("ENOENT")]);
    let err = rename_retry(
        "a",
        "b",
        RenameRetryOptions {
            platform: Some("win32".into()),
            rename: Some(rename),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&err), "ENOENT");

    let (rename, _) = rename_failing(vec![Some("EPERM")]);
    let err = rename_retry(
        "a",
        "b",
        RenameRetryOptions {
            platform: Some("linux".into()),
            rename: Some(rename.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&err), "EPERM");

    let (sleep, sleeps) = recording_sleep();
    let err = rename_retry(
        "a",
        "b",
        RenameRetryOptions {
            platform: Some("win32".into()),
            attempts: Some(3),
            sleep: Some(sleep),
            rename: Some(rename),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&err), "EPERM");
    assert_eq!(sleeps.lock().len(), 2);
}

// Not in the TypeScript tests: the real rename, and the helpers the port had to write anew.

#[tokio::test]
async fn renames_a_real_file_and_names_a_real_error() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a"), b"x").unwrap();
    rename_retry(
        dir.path().join("a"),
        dir.path().join("b"),
        RenameRetryOptions::default(),
    )
    .await
    .unwrap();
    assert!(dir.path().join("b").is_file());
    let err = rename_retry(
        dir.path().join("missing"),
        dir.path().join("c"),
        RenameRetryOptions::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(error_code(&err), "ENOENT");
    for code in ["EPERM", "EACCES", "EBUSY", "ENOENT", "EEXIST", "ENOTEMPTY"] {
        assert_eq!(error_code(&busy(code)), code);
    }
}

#[test]
fn a_file_time_is_computed_as_node_does() {
    use std::time::{Duration, UNIX_EPOCH};
    // Node's own results: `(sec + nsec / 1e9) * 1000` gives ...2.3755 and ...3.1677 for the first two.
    for (nanos, expected) in [
        (2_375_700, 1_755_555_555_002.375_7),
        (3_167_600, 1_755_555_555_003.167_5),
        (123_456_700, 1_755_555_555_123.456_8),
        (0, 1_755_555_555_000.0),
    ] {
        assert_eq!(
            system_time_ms(UNIX_EPOCH + Duration::new(1_755_555_555, nanos)),
            expected
        );
    }
    assert_eq!(system_time_ms(UNIX_EPOCH), 0.0);
    assert_eq!(system_time_ms(UNIX_EPOCH - Duration::from_secs(2)), -2000.0);
    assert_eq!(
        system_time_ms(UNIX_EPOCH - Duration::from_millis(1250)),
        -1250.0
    );
}

#[tokio::test]
async fn lists_a_folder_by_name() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["c", "a", "b"] {
        std::fs::write(dir.path().join(name), b"").unwrap();
    }
    let names: Vec<String> = list_dir(dir.path())
        .await
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[test]
fn a_missing_file_is_missing() {
    assert!(is_missing(&io_error_from_code("ENOENT")));
    assert!(is_missing(&io::Error::new(
        io::ErrorKind::NotFound,
        "a fake's own error"
    )));
    assert!(!is_missing(&io_error_from_code("EPERM")));
    let dir = tempfile::tempdir().unwrap();
    let err = std::fs::read_dir(dir.path().join("missing")).unwrap_err();
    assert!(is_missing_folder(&err));
}

// ERROR_BAD_NETPATH and ERROR_BAD_NET_NAME: Rust's kind is NotFound, Node's code is UNKNOWN.
#[cfg(windows)]
#[tokio::test]
async fn a_share_that_cannot_be_reached_is_not_a_missing_file() {
    for raw in [53, 67] {
        let err = io::Error::from_raw_os_error(raw);
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(error_code(&err), "UNKNOWN");
        assert!(!is_missing(&err));
    }
    assert_eq!(error_code(&io_error_from_code("UNKNOWN")), "UNKNOWN");
    // A file where the folder should be: ENOTDIR for Node's readdir.
    assert!(!is_missing_folder(&io::Error::from_raw_os_error(267)));
}

#[tokio::test]
async fn walks_breadth_first_skipping_hidden_entries_and_refused_folders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("a").join("deep")).unwrap();
    std::fs::create_dir_all(root.join("skip").join("inner")).unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    std::fs::write(root.join("a").join("f.txt"), b"1").unwrap();
    std::fs::write(root.join("a").join("deep").join("g.txt"), b"1").unwrap();
    std::fs::write(root.join("top.json"), "\u{FEFF}{\"n\": 1}").unwrap();

    let options = WalkOptions {
        enter_dir: Some(Arc::new(|_path, name, _depth| name != "skip")),
        ..Default::default()
    };
    let entries = walk(root, options).collect().await;
    let mut seen: Vec<(String, usize, bool)> = entries
        .iter()
        .map(|e| (e.name.clone(), e.depth, e.is_directory))
        .collect();
    // Every depth-0 entry comes before any deeper one.
    let depths: Vec<usize> = seen.iter().map(|e| e.1).collect();
    let mut sorted = depths.clone();
    sorted.sort();
    assert_eq!(depths, sorted);
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("a".to_string(), 0, true),
            ("deep".to_string(), 1, true),
            ("f.txt".to_string(), 1, false),
            ("g.txt".to_string(), 2, false),
            ("skip".to_string(), 0, true),
            ("top.json".to_string(), 0, false),
        ]
    );

    let shallow = walk(
        root,
        WalkOptions {
            max_depth: Some(0),
            skip_hidden: Some(false),
            ..Default::default()
        },
    )
    .collect()
    .await;
    assert!(shallow.iter().all(|e| e.depth == 0));
    assert!(shallow.iter().any(|e| e.name == ".hidden"));

    // A root typed with '/' gives paths with the platform's separators only, compared as text.
    let slashes = root.to_string_lossy().replace('\\', "/");
    let entries = walk(&slashes, WalkOptions::default()).collect().await;
    let top = entries.iter().find(|e| e.name == "top.json").unwrap();
    assert_eq!(
        top.path.to_string_lossy(),
        root.join("top.json").to_string_lossy()
    );

    assert!(list_dir(root.join("missing")).await.is_empty());
    let json: Option<serde_json::Value> = read_json(root.join("top.json")).await;
    assert_eq!(json, Some(serde_json::json!({ "n": 1 })));
}
