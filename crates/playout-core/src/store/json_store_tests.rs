// Port of src/main/store/json-store.test.ts.

use std::fs;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::json_store::{on_store_write_error, FileReader, JsonStore, JsonStoreOptions};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct N {
    n: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct B {
    b: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct A {
    a: B,
}

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new().prefix(prefix).tempdir().unwrap()
}

fn store_of(file: PathBuf, n: i64) -> JsonStore<N> {
    JsonStore::new(JsonStoreOptions::new(file, move || N { n }))
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
}

#[tokio::test]
async fn starts_from_defaults_and_persists_atomically() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("a.json");
    let store: JsonStore<N> =
        JsonStore::new(JsonStoreOptions::new(file.clone(), || N { n: 1 }).debounce_ms(1));
    assert_eq!(store.load().await.unwrap(), N { n: 1 });
    store.set(|d| d.n = 5);
    store.flush().await;
    assert_eq!(read_json(&file), json!({ "n": 5 }));
    let again = store_of(file.clone(), 1);
    assert_eq!(again.load().await.unwrap(), N { n: 5 });
    assert_eq!(names(dir.path()), vec!["a.json"]);
}

#[tokio::test]
async fn writes_indented_by_default_and_without_indentation_when_compact() {
    let dir = temp_dir("playout-store-");
    let pretty: JsonStore<A> = JsonStore::new(JsonStoreOptions::new(
        dir.path().join("pretty.json"),
        || A { a: B { b: 1 } },
    ));
    let compact: JsonStore<A> = JsonStore::new(
        JsonStoreOptions::new(dir.path().join("compact.json"), || A { a: B { b: 1 } })
            .compact(true),
    );
    let (a, b) = tokio::join!(pretty.load(), compact.load());
    a.unwrap();
    b.unwrap();
    tokio::join!(pretty.flush(), compact.flush());
    assert_eq!(
        fs::read_to_string(dir.path().join("pretty.json")).unwrap(),
        "{\n  \"a\": {\n    \"b\": 1\n  }\n}"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("compact.json")).unwrap(),
        "{\"a\":{\"b\":1}}"
    );
    let again: JsonStore<A> = JsonStore::new(JsonStoreOptions::new(
        dir.path().join("compact.json"),
        || A { a: B { b: 0 } },
    ));
    assert_eq!(again.load().await.unwrap(), A { a: B { b: 1 } });
}

#[tokio::test]
async fn removes_its_temp_file_when_a_write_fails() {
    // A folder where the file should be: the temp file is written, the rename over the folder fails.
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("blocked.json");
    fs::create_dir(&file).unwrap();
    let store = store_of(file, 1);
    assert!(!store.try_flush().await);
    assert_eq!(names(dir.path()), vec!["blocked.json"]);
}

#[tokio::test]
async fn still_writes_every_max_wait_ms_while_sets_keep_arriving_faster_than_the_debounce() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("d.json");
    let store: JsonStore<N> = JsonStore::new(
        JsonStoreOptions::new(file.clone(), || N { n: 0 })
            .debounce_ms(40)
            .max_wait_ms(120),
    );
    store.load().await.unwrap();
    let mut writes: Vec<i64> = Vec::new();
    let started = Instant::now();
    // A set every 10 ms for 300 ms: a plain trailing debounce of 40 ms would not write before the end.
    for i in 1..=30 {
        store.set(|d| d.n = i);
        tokio::time::sleep(Duration::from_millis(10)).await;
        // Not written yet: nothing to read.
        if let Ok(text) = fs::read_to_string(&file) {
            if let Ok(value) = serde_json::from_str::<N>(&text) {
                if !writes.contains(&value.n) {
                    writes.push(value.n);
                }
            }
        }
    }
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(writes.len() >= 2, "{writes:?}");
    assert!(writes[0] < 30);
    store.flush().await;
    assert_eq!(read_json(&file), json!({ "n": 30 }));
}

#[tokio::test]
async fn keeps_a_bak_of_a_corrupt_file_and_falls_back_to_defaults() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("b.json");
    fs::write(&file, "{not json").unwrap();
    let store = store_of(file.clone(), 7);
    assert_eq!(store.load().await.unwrap(), N { n: 7 });
    assert_eq!(
        fs::read_to_string(dir.path().join("b.json.bak")).unwrap(),
        "{not json"
    );
}

async fn load_corrupt(file: &Path, text: &str) {
    fs::write(file, text).unwrap();
    store_of(file.to_path_buf(), 7).load().await.unwrap();
}

#[tokio::test]
async fn never_overwrites_an_earlier_backup_of_a_corrupt_file() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("g.json");
    load_corrupt(&file, "{first").await;
    load_corrupt(&file, "{second").await;
    assert_eq!(
        fs::read_to_string(dir.path().join("g.json.bak")).unwrap(),
        "{first"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("g.json.bak.1")).unwrap(),
        "{second"
    );
    // The same corrupt file seen again (nothing was written in between) takes no further slot.
    load_corrupt(&file, "{second").await;
    load_corrupt(&file, "{first").await;
    assert_eq!(
        names(dir.path()),
        vec!["g.json", "g.json.bak", "g.json.bak.1"]
    );
}

#[tokio::test]
async fn keeps_a_capped_number_of_backups_the_oldest_stay_the_last_slot_holds_the_newest() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("h.json");
    for i in 0..8 {
        load_corrupt(&file, &format!("{{corrupt {i}")).await;
    }
    assert_eq!(
        names(dir.path()),
        vec![
            "h.json",
            "h.json.bak",
            "h.json.bak.1",
            "h.json.bak.2",
            "h.json.bak.3",
            "h.json.bak.4"
        ]
    );
    let bak =
        |suffix: &str| fs::read_to_string(dir.path().join(format!("h.json{suffix}"))).unwrap();
    assert_eq!(bak(".bak"), "{corrupt 0");
    assert_eq!(bak(".bak.3"), "{corrupt 3");
    assert_eq!(bak(".bak.4"), "{corrupt 7");
}

#[tokio::test]
async fn tells_the_caller_whether_a_flush_reached_the_disk_without_rejecting() {
    let dir = temp_dir("playout-store-");
    let good = store_of(dir.path().join("i.json"), 1);
    assert!(good.try_flush().await);
    // A path under a file cannot be written.
    fs::write(dir.path().join("blocker"), "x").unwrap();
    let bad = store_of(dir.path().join("blocker").join("bad.json"), 1);
    assert!(!bad.try_flush().await);
    bad.flush().await;
    // A failed write does not taint the next store's (or the next write's) result.
    assert!(good.try_flush().await);
}

/// The store's reader with the first `fail_first` reads failing as `kind` (TS: a spy on fs.readFile), or every read
/// while `always` is set. Counts the reads.
fn failing_reader(
    kind: ErrorKind,
    message: &'static str,
    fail_first: usize,
    always: Arc<AtomicBool>,
    reads: Arc<AtomicUsize>,
) -> FileReader {
    Arc::new(move |file| {
        let n = reads.fetch_add(1, Ordering::SeqCst);
        let fail = n < fail_first || always.load(Ordering::SeqCst);
        Box::pin(async move {
            if fail {
                Err(Error::new(kind, message))
            } else {
                tokio::fs::read(file).await
            }
        })
    })
}

#[tokio::test(start_paused = true)]
async fn retries_a_file_that_is_temporarily_locked_instead_of_treating_it_as_missing() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("e.json");
    fs::write(&file, json!({ "n": 9 }).to_string()).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let store: JsonStore<N> = JsonStore::with_reader(
        JsonStoreOptions::new(file, || N { n: 1 }),
        failing_reader(
            ErrorKind::ResourceBusy,
            "locked",
            1,
            Arc::new(AtomicBool::new(false)),
            reads.clone(),
        ),
    );
    assert_eq!(store.load().await.unwrap(), N { n: 9 });
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn rejects_a_file_that_stays_unreadable_and_can_load_it_once_it_is_readable() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("f.json");
    fs::write(&file, json!({ "n": 9 }).to_string()).unwrap();
    let denied = Arc::new(AtomicBool::new(true));
    let store: JsonStore<N> = JsonStore::with_reader(
        JsonStoreOptions::new(file.clone(), || N { n: 1 }),
        failing_reader(
            ErrorKind::PermissionDenied,
            "denied",
            0,
            denied.clone(),
            Arc::new(AtomicUsize::new(0)),
        ),
    );
    let err = store.load().await.unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("Could not read") && message.contains("denied"),
        "{message}"
    );
    denied.store(false, Ordering::SeqCst);
    assert_eq!(read_json(&file), json!({ "n": 9 }));
    assert_eq!(store.load().await.unwrap(), N { n: 9 });
}

// Port-only: Rust's error kind for a share that cannot be reached is NotFound; the defaults would then overwrite the
// file on the next write.
#[cfg(windows)]
#[tokio::test(start_paused = true)]
async fn a_file_on_a_share_that_cannot_be_reached_is_no_missing_file() {
    let dir = temp_dir("playout-store-");
    for raw in [53, 67] {
        let store: JsonStore<N> = JsonStore::with_reader(
            JsonStoreOptions::new(dir.path().join("share.json"), || N { n: 1 }),
            Arc::new(move |_file| {
                Box::pin(async move { Err::<Vec<u8>, _>(Error::from_raw_os_error(raw)) })
            }),
        );
        let err = store.load().await.unwrap_err();
        assert!(format!("{err:#}").contains("Could not read"), "{err:#}");
    }
}

// Port-only: JSON.parse took a text cut in the middle of an emoji, so a file holding one must not read as corrupt.
#[tokio::test]
async fn reads_a_file_with_half_a_surrogate_pair_instead_of_starting_from_defaults() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("j.json");
    fs::write(&file, r#"{"cut":"a\ud83d","whole":"\ud83d\ude00"}"#).unwrap();
    let store: JsonStore<Value> = JsonStore::new(JsonStoreOptions::new(file, || json!({})));
    assert_eq!(
        store.load().await.unwrap(),
        json!({ "cut": "a\u{FFFD}", "whole": "\u{1F600}" })
    );
    assert_eq!(names(dir.path()), vec!["j.json"]);
}

#[tokio::test]
async fn normalizes_loaded_data() {
    let dir = temp_dir("playout-store-");
    let file = dir.path().join("c.json");
    fs::write(&file, json!({ "n": "x" }).to_string()).unwrap();
    let store: JsonStore<N> =
        JsonStore::new(JsonStoreOptions::new(file, || N { n: 0 }).normalize(|raw| {
            Some(N {
                n: raw.get("n").and_then(Value::as_i64).unwrap_or(42),
            })
        }));
    assert_eq!(store.load().await.unwrap(), N { n: 42 });
}

// TS: 'reports a write that fails, and writes a BigInt as its decimal string'. The BigInt half has no Rust
// counterpart (no value of a Rust store is a BigInt; see notes/not-ported/core_store_1.md).
#[tokio::test]
async fn reports_a_write_that_fails() {
    let root = temp_dir("playout-store-sink-");
    let errors: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = errors.clone();
    // Other tests' failed writes reach the one sink too: only this test's file is counted.
    let own = root.path().to_path_buf();
    on_store_write_error(Some(Arc::new(move |file, _err| {
        if file.starts_with(&own) {
            seen.lock().push(file.to_path_buf());
        }
    })));
    let ok: JsonStore<Value> =
        JsonStore::new(JsonStoreOptions::new(root.path().join("ok.json"), || {
            json!({})
        }));
    ok.set(|d| d["id"] = json!("76561197960287930"));
    ok.flush().await;
    assert_eq!(
        read_json(&root.path().join("ok.json")),
        json!({ "id": "76561197960287930" })
    );
    // A path under a file cannot be written.
    fs::write(root.path().join("blocker"), "x").unwrap();
    let bad_file = root.path().join("blocker").join("bad.json");
    let bad: JsonStore<Value> =
        JsonStore::new(JsonStoreOptions::new(bad_file.clone(), || json!({})));
    bad.set(|_| {});
    bad.flush().await;
    let reported = errors.lock().clone();
    on_store_write_error(None);
    assert_eq!(reported, vec![bad_file]);
}

// Port-only: the stores that keep what they cannot read back their file up once.
#[tokio::test]
async fn tells_whether_a_backup_of_the_file_is_there() {
    let dir = temp_dir("playout-store-backup-");
    let file = dir.path().join("x.json");
    fs::write(&file, r#"{"n":3}"#).unwrap();
    let store = store_of(file, 1);
    store.load().await.unwrap();
    assert!(!store.has_backup().await);
    store.back_up_file().await.unwrap();
    assert!(store.has_backup().await);
    assert_eq!(read_json(&dir.path().join("x.json.bak")), json!({ "n": 3 }));
}
