use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::log_file_sink::{create_log_file_sink, LogFileSinkOptions};

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-logsink-")
        .tempdir()
        .expect("a temporary folder")
}

#[test]
fn appends_each_line_at_once_creating_the_folder() {
    let dir = temp_dir();
    let file = dir.path().join("logs").join("main.log");
    let target = file.clone();
    let sink = create_log_file_sink(LogFileSinkOptions {
        resolve_path: Box::new(move || Some(target.clone())),
        max_bytes: 1_000_000,
        on_trouble: Box::new(|_| {}),
    });
    sink.write("PlayOut 1.2.3 starting (packaged)");
    sink.write("[warn] something");
    assert_eq!(
        fs::read_to_string(&file).unwrap(),
        "PlayOut 1.2.3 starting (packaged)\n[warn] something\n"
    );
    assert_eq!(sink.path(), Some(file));
}

#[test]
fn keeps_writing_after_a_failed_first_write_and_reports_both() {
    // The logs "folder" is a file at first, so the first write fails the way a locked or missing folder does.
    let dir = temp_dir();
    let logs = dir.path().join("logs");
    fs::write(&logs, "in the way").unwrap();
    let trouble: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = trouble.clone();
    let target = logs.join("main.log");
    let sink = create_log_file_sink(LogFileSinkOptions {
        resolve_path: Box::new(move || Some(target.clone())),
        max_bytes: 1_000_000,
        on_trouble: Box::new(move |t| seen.lock().push(t.to_string())),
    });
    sink.write("lost 1");
    sink.write("lost 2");
    assert_eq!(sink.failed_writes(), 2);
    assert_eq!(trouble.lock().len(), 1);
    assert!(trouble.lock()[0].contains("cannot be written"));

    fs::remove_file(&logs).unwrap();
    sink.write("kept");
    assert_eq!(fs::read_to_string(logs.join("main.log")).unwrap(), "kept\n");
    assert!(trouble.lock()[1].contains("writable again (2 line(s) lost)"));
}

#[test]
fn waits_for_a_path_and_rotates_at_max_bytes() {
    let dir = temp_dir();
    let file = dir.path().join("main.log");
    let ready = Arc::new(AtomicBool::new(false));
    let is_ready = ready.clone();
    let target: PathBuf = file.clone();
    let sink = create_log_file_sink(LogFileSinkOptions {
        resolve_path: Box::new(move || is_ready.load(Ordering::SeqCst).then(|| target.clone())),
        max_bytes: 10,
        on_trouble: Box::new(|_| {}),
    });
    sink.write("dropped: no path yet");
    assert_eq!(sink.path(), None);
    ready.store(true, Ordering::SeqCst);
    sink.write("0123456789ab");
    sink.write("next");
    assert_eq!(
        fs::read_to_string(dir.path().join("main.old.log")).unwrap(),
        "0123456789ab\n"
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "next\n");
}
