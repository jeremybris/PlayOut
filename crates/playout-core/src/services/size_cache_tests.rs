use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

use super::size_cache::{
    create_size_cache, create_size_cache_with_clock, SizeCache, SizeCacheGetOptions,
    SIZE_CACHE_TTL_MS,
};
use crate::logger::Logger;
use crate::scrapers::http::{HttpError, HttpErrorInfo};

const REFRESH: Option<SizeCacheGetOptions> = Some(SizeCacheGetOptions { refresh: true });

type Answer = BoxFuture<'static, anyhow::Result<Option<i64>>>;

struct Dir {
    dir: TempDir,
    file: PathBuf,
}

impl Dir {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("playout-size-cache-")
            .tempdir()
            .unwrap();
        let file = dir.path().join("sub").join("install-sizes.json");
        Dir { dir, file }
    }

    fn cache(&self) -> SizeCache {
        create_size_cache(Some(self.file.clone()), Logger::silent())
    }

    fn read(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&self.file).unwrap()).unwrap()
    }

    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.file.parent().unwrap()).unwrap();
        std::fs::write(&self.file, text).unwrap();
    }
}

fn memory() -> SizeCache {
    create_size_cache(None, Logger::silent())
}

fn keys(value: &Value) -> Vec<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

/// `vi.fn`: counts its calls and gives the queued answers in order, then `then` for ever.
struct Fetch {
    calls: Arc<AtomicUsize>,
    queued: Arc<Mutex<VecDeque<Answer>>>,
    then: Option<i64>,
}

impl Fetch {
    fn always(value: Option<i64>) -> Self {
        Self::queue(Vec::new(), value)
    }

    fn queue(answers: Vec<Answer>, then: Option<i64>) -> Self {
        Fetch {
            calls: Arc::default(),
            queued: Arc::new(Mutex::new(answers.into())),
            then,
        }
    }

    fn ask(&self) -> impl FnOnce() -> Answer + Send + 'static {
        let (calls, queued, then) = (self.calls.clone(), self.queued.clone(), self.then);
        move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let next = queued.lock().pop_front();
            next.unwrap_or_else(|| gives(then))
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    async fn wait_for_calls(&self, calls: usize) {
        for _ in 0..500 {
            if self.calls() == calls {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        panic!("fetched {} times, not {calls}", self.calls());
    }
}

fn gives(value: Option<i64>) -> Answer {
    async move { Ok(value) }.boxed()
}

fn fails(message: &'static str) -> Answer {
    async move { Err(anyhow::anyhow!(message)) }.boxed()
}

/// An answer given later, through the sender.
fn deferred() -> (oneshot::Sender<anyhow::Result<Option<i64>>>, Answer) {
    let (tx, rx) = oneshot::channel();
    (tx, async move { rx.await? }.boxed())
}

/// Two asks for one key at the same time.
fn two_asks(
    cache: &SizeCache,
    key: &'static str,
    fetch: &Fetch,
) -> [tokio::task::JoinHandle<anyhow::Result<Option<i64>>>; 2] {
    [(); 2].map(|()| {
        let (cache, ask) = (cache.clone(), fetch.ask());
        tokio::spawn(async move { cache.get(key, ask, None).await })
    })
}

// --- createSizeCache ---

#[tokio::test]
async fn answers_a_fresh_key_from_the_cache_without_fetching_again() {
    let dir = Dir::new();
    let cache = dir.cache();
    let fetch = Fetch::always(Some(42));
    for _ in 0..2 {
        let size = cache.get("steam:620", fetch.ask(), None).await.unwrap();
        assert_eq!(size, Some(42));
    }
    assert_eq!(fetch.calls(), 1);
    // Another key is its own answer.
    let other = Fetch::always(Some(7));
    let size = cache.get("steam:621", other.ask(), None).await.unwrap();
    assert_eq!(size, Some(7));
    assert_eq!(other.calls(), 1);
    cache.flush().await;
}

#[tokio::test]
async fn fetches_again_once_the_answer_is_older_than_the_ttl() {
    let dir = Dir::new();
    let start = 1_700_000_000_000;
    let clock = Arc::new(AtomicI64::new(start));
    let now = clock.clone();
    let cache = create_size_cache_with_clock(
        Some(dir.file.clone()),
        Logger::silent(),
        Arc::new(move || now.load(Ordering::SeqCst)),
    );
    let fetch = Fetch::queue(vec![gives(Some(1)), gives(Some(2))], None);
    let ask = || async { cache.get("gog:1", fetch.ask(), None).await.unwrap() };
    assert_eq!(ask().await, Some(1));
    clock.store(start + SIZE_CACHE_TTL_MS - 1, Ordering::SeqCst);
    assert_eq!(ask().await, Some(1));
    assert_eq!(fetch.calls(), 1);
    clock.store(start + SIZE_CACHE_TTL_MS, Ordering::SeqCst);
    assert_eq!(ask().await, Some(2));
    assert_eq!(fetch.calls(), 2);
    // The new answer is fresh from its own time.
    clock.store(start + SIZE_CACHE_TTL_MS + 1000, Ordering::SeqCst);
    assert_eq!(ask().await, Some(2));
    assert_eq!(fetch.calls(), 2);
    cache.flush().await;
}

#[tokio::test]
async fn keeps_an_answer_of_none_undefined_and_does_not_ask_again() {
    let dir = Dir::new();
    let cache = dir.cache();
    let fetch = Fetch::always(None);
    for _ in 0..2 {
        let size = cache.get("search:hades", fetch.ask(), None).await.unwrap();
        assert_eq!(size, None);
    }
    assert_eq!(fetch.calls(), 1);
    cache.flush().await;
    assert_eq!(dir.read()["search:hades"].get("value"), Some(&Value::Null));
}

#[tokio::test]
async fn does_not_store_a_failure_the_next_ask_fetches_again() {
    let dir = Dir::new();
    let cache = dir.cache();
    let fetch = Fetch::queue(vec![fails("503"), gives(Some(9))], None);
    let err = cache.get("req:620", fetch.ask(), None).await.unwrap_err();
    assert!(err.to_string().contains("503"));
    let size = cache.get("req:620", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(9));
    assert_eq!(fetch.calls(), 2);
    cache.flush().await;
    assert_eq!(keys(&dir.read()), ["req:620"]);
}

#[tokio::test]
async fn shares_one_fetch_between_concurrent_asks_for_a_key() {
    let dir = Dir::new();
    let cache = dir.cache();
    let (gate, answer) = deferred();
    let fetch = Fetch::queue(vec![answer], None);
    let [a, b] = two_asks(&cache, "steam:1", &fetch);
    fetch.wait_for_calls(1).await;
    gate.send(Ok(Some(5))).unwrap();
    assert_eq!(a.await.unwrap().unwrap(), Some(5));
    assert_eq!(b.await.unwrap().unwrap(), Some(5));
    assert_eq!(fetch.calls(), 1);
    cache.flush().await;
}

#[tokio::test]
async fn shares_a_failing_fetch_too_and_a_later_ask_starts_a_new_one() {
    let dir = Dir::new();
    let cache = dir.cache();
    let (gate, answer) = deferred();
    let fetch = Fetch::queue(vec![answer, gives(Some(3))], None);
    let [a, b] = two_asks(&cache, "steam:1", &fetch);
    fetch.wait_for_calls(1).await;
    gate.send(Err(anyhow::anyhow!("offline"))).unwrap();
    for ask in [a, b] {
        let err = ask.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("offline"));
    }
    let size = cache.get("steam:1", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(3));
    assert_eq!(fetch.calls(), 2);
    cache.flush().await;
}

#[tokio::test]
async fn writes_the_answers_to_its_file_on_flush_creating_the_folder() {
    let dir = Dir::new();
    let cache = dir.cache();
    for (key, value) in [("steam:620", Some(11)), ("gog:7", None)] {
        let fetch = Fetch::always(value);
        cache.get(key, fetch.ask(), None).await.unwrap();
    }
    cache.flush().await;
    let saved = dir.read();
    for (key, value) in [("steam:620", json!(11)), ("gog:7", Value::Null)] {
        assert!(saved[key]["at"].is_number());
        assert_eq!(
            saved[key],
            json!({ "value": value, "at": saved[key]["at"] })
        );
    }
    // No temp file left behind.
    let names: Vec<_> = std::fs::read_dir(dir.dir.path().join("sub"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["install-sizes.json"]);
}

#[tokio::test]
async fn flush_without_a_pending_change_and_without_a_file_is_harmless() {
    let dir = Dir::new();
    memory().flush().await;
    let cache = memory();
    let fetch = Fetch::always(Some(4));
    for _ in 0..2 {
        assert_eq!(cache.get("k", fetch.ask(), None).await.unwrap(), Some(4));
    }
    assert_eq!(fetch.calls(), 1);
    cache.flush().await;
    assert!(!dir.file.exists());
}

#[tokio::test]
async fn ignores_a_corrupt_file_and_starts_empty() {
    let dir = Dir::new();
    dir.write("{ not json");
    let cache = dir.cache();
    let fetch = Fetch::always(Some(8));
    let size = cache.get("steam:1", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(8));
    assert_eq!(fetch.calls(), 1);
    cache.flush().await;
    assert_eq!(dir.read()["steam:1"]["value"], 8);
}

#[tokio::test]
async fn skips_malformed_entries_of_an_otherwise_valid_file() {
    let dir = Dir::new();
    let at = Utc::now().timestamp_millis();
    dir.write(
        &json!({
            "good": { "value": 1, "at": at },
            "none": { "value": null, "at": at },
            "noTime": { "value": 2 },
            "badValue": { "value": "x", "at": at },
            "nothing": null
        })
        .to_string(),
    );
    let cache = dir.cache();
    let fetch = Fetch::always(Some(99));
    let size = cache.get("good", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(1));
    let size = cache.get("none", fetch.ask(), None).await.unwrap();
    assert_eq!(size, None);
    assert_eq!(fetch.calls(), 0);
    for key in ["noTime", "badValue", "nothing"] {
        let size = cache.get(key, fetch.ask(), None).await.unwrap();
        assert_eq!(size, Some(99), "{key}");
    }
    assert_eq!(fetch.calls(), 3);
    cache.flush().await;
}

#[tokio::test]
async fn ignores_a_file_that_holds_an_array() {
    let dir = Dir::new();
    dir.write(&json!([{ "value": 1, "at": Utc::now().timestamp_millis() }]).to_string());
    let fetch = Fetch::always(Some(6));
    let size = dir.cache().get("0", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(6));
    assert_eq!(fetch.calls(), 1);
}

#[tokio::test]
async fn reloads_the_answers_a_previous_cache_wrote() {
    let dir = Dir::new();
    let first = dir.cache();
    for (key, value) in [("steam:620", Some(11)), ("search:portal", None)] {
        let fetch = Fetch::always(value);
        first.get(key, fetch.ask(), None).await.unwrap();
    }
    first.flush().await;

    let second = dir.cache();
    let fetch = Fetch::always(Some(1));
    let size = second.get("steam:620", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(11));
    let size = second.get("search:portal", fetch.ask(), None).await;
    assert_eq!(size.unwrap(), None);
    assert_eq!(fetch.calls(), 0);
}

#[tokio::test]
async fn refetches_a_reloaded_answer_that_has_gone_stale() {
    let dir = Dir::new();
    let at = Utc::now().timestamp_millis() - SIZE_CACHE_TTL_MS - 1;
    dir.write(&json!({ "steam:1": { "value": 1, "at": at } }).to_string());
    let fetch = Fetch::always(Some(2));
    let size = dir.cache().get("steam:1", fetch.ask(), None).await.unwrap();
    assert_eq!(size, Some(2));
    assert_eq!(fetch.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn coalesces_writes_nothing_is_written_before_the_delay_then_once() {
    let dir = Dir::new();
    let cache = dir.cache();
    for (key, value) in [("a", 1), ("b", 2)] {
        let fetch = Fetch::always(Some(value));
        cache.get(key, fetch.ask(), None).await.unwrap();
    }
    assert!(!dir.file.exists());
    tokio::time::sleep(Duration::from_millis(2000)).await;
    for _ in 0..500 {
        if dir.file.exists() {
            break;
        }
        // Real time: the write is on a real thread.
        std::thread::sleep(Duration::from_millis(2));
        tokio::task::yield_now().await;
    }
    let mut saved = keys(&dir.read());
    saved.sort();
    assert_eq!(saved, ["a", "b"]);
}

/// Not in the TS tests: callers tell an HTTP failure by its status, also when they shared the fetch.
#[tokio::test]
async fn a_shared_http_failure_keeps_its_status() {
    let cache = memory();
    let (gate, answer) = deferred();
    let fetch = Fetch::queue(vec![answer], None);
    let asks = two_asks(&cache, "epic:x", &fetch);
    fetch.wait_for_calls(1).await;
    let err = HttpError::new(
        "HTTP 401",
        HttpErrorInfo {
            status: 401,
            ..Default::default()
        },
    );
    gate.send(Err(err.into())).unwrap();
    for ask in asks {
        let err = ask.await.unwrap().unwrap_err();
        assert_eq!(err.downcast_ref::<HttpError>().map(|e| e.status), Some(401));
    }
}

// --- refresh ---

#[tokio::test]
async fn asks_again_once_per_run_even_while_the_answer_is_fresh() {
    let cache = memory();
    let fetch = Fetch::always(Some(1));
    for options in [None, REFRESH, REFRESH] {
        cache.get("steam:1", fetch.ask(), options).await.unwrap();
    }
    assert_eq!(fetch.calls(), 1);
}

// --- refresh at the start of a run ---

#[tokio::test]
async fn keeps_the_old_answer_when_asking_again_fails() {
    let dir = Dir::new();
    let now = Utc::now().timestamp_millis();
    let cache_at = |at: i64| {
        create_size_cache_with_clock(
            Some(dir.file.clone()),
            Logger::silent(),
            Arc::new(move || at),
        )
    };
    let first = cache_at(now);
    let fetch = Fetch::always(Some(5));
    first.get("steam:1", fetch.ask(), None).await.unwrap();
    first.flush().await;
    // The next run, 13 hours later: the refresh fails, the known size stands.
    let next = cache_at(now + 13 * 60 * 60 * 1000);
    let failing = Fetch::queue(vec![fails("429")], None);
    let size = next.get("steam:1", failing.ask(), REFRESH).await.unwrap();
    assert_eq!(size, Some(5));
    assert_eq!(failing.calls(), 1);
}

#[tokio::test]
async fn does_not_ask_again_an_answer_younger_than_12_hours() {
    let cache = memory();
    let first = Fetch::always(Some(5));
    cache.get("steam:2", first.ask(), None).await.unwrap();
    let next = memory();
    let fetch = Fetch::always(Some(6));
    // A new run (a new cache object) with a recent answer: no request.
    let recent = Fetch::always(Some(1));
    next.get("steam:3", recent.ask(), None).await.unwrap();
    let size = next.get("steam:3", fetch.ask(), REFRESH).await.unwrap();
    assert_eq!(size, Some(1));
    assert_eq!(fetch.calls(), 0);
}
