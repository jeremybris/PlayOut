// The local cache of store sizes (ARCHITECTURE.md §4.11): what api.steamcmd.net, GOG and the Steam store answered,
// keyed by store id ("steam:620", "gog:1207658924", "search:hades" -> a Steam app id, "req:620"). A game imported
// again, a second copy of the same game or a library reset reuses the answer instead of asking the store again.
// Answers of "none" are kept too; failures never are.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::task::AbortHandle;

use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};
use crate::scrapers::http::HttpError;
use crate::scrapers::steam_store::describe_error;

/// An answer is asked again after this long.
pub const SIZE_CACHE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// `refresh` (the full scan of a run) asks again only answers older than this: several launches in a day do not ask
/// api.steamcmd.net for every game each time.
pub const SIZE_REFRESH_AGE_MS: i64 = 12 * 60 * 60 * 1000;
/// Writes are coalesced: a background pass answers hundreds of games in a row.
const WRITE_DELAY: Duration = Duration::from_millis(2000);

#[derive(Debug, Clone, Copy, Serialize)]
struct Entry {
    /// The number the store gave (bytes, or a Steam app id for a search); null = it had none.
    value: Option<i64>,
    at: i64,
}

/// The options of [`SizeCache::get`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SizeCacheGetOptions {
    /// Ask the store again (once per run) when the answer is older than [`SIZE_REFRESH_AGE_MS`].
    pub refresh: bool,
}

/// The clock, in epoch milliseconds (the TS tests mocked `Date.now`).
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// A running fetch and what every ask that shares it gets.
type SharedFetch = Shared<BoxFuture<'static, Result<Option<i64>, Arc<anyhow::Error>>>>;

struct State {
    entries: IndexMap<String, Entry>,
    inflight: HashMap<String, SharedFetch>,
    /// Keys fetched since the app started: `refresh` asks the store again only once per run.
    fetched_this_run: HashSet<String>,
    /// The scheduled write: its number and its task.
    timer: Option<(u64, AbortHandle)>,
    timers: u64,
}

struct Inner {
    file: Option<PathBuf>,
    log: Logger,
    now: Clock,
    /// Filled by the first ask, which reads the file.
    state: OnceCell<Mutex<State>>,
    /// Writes run one after the other.
    writing: Mutex<()>,
}

/// The cache; a cheap handle (clones share the one cache).
#[derive(Clone)]
pub struct SizeCache {
    inner: Arc<Inner>,
}

/// `file` None keeps the cache in memory only (tests).
pub fn create_size_cache(file: Option<PathBuf>, log: Logger) -> SizeCache {
    create_size_cache_with_clock(file, log, Arc::new(|| Utc::now().timestamp_millis()))
}

/// [`create_size_cache`] with its clock (tests).
pub(crate) fn create_size_cache_with_clock(
    file: Option<PathBuf>,
    log: Logger,
    now: Clock,
) -> SizeCache {
    SizeCache {
        inner: Arc::new(Inner {
            file,
            log,
            now,
            state: OnceCell::new(),
            writing: Mutex::new(()),
        }),
    }
}

/// An error every ask that shared a failed fetch gets, reading like the original.
#[derive(Debug, Clone)]
struct SharedFetchError(Arc<anyhow::Error>);

impl std::fmt::Display for SharedFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.0, f)
    }
}

impl std::error::Error for SharedFetchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// The shared error as an error of one's own. An [`HttpError`] stays one: callers look at its status.
fn rethrow(err: Arc<anyhow::Error>) -> anyhow::Error {
    match err.downcast_ref::<HttpError>() {
        Some(http) => http.clone().into(),
        None => SharedFetchError(err).into(),
    }
}

/// A JSON number as a whole one. PORT-NOTE: sizes and app ids are integers here; a fraction (only the TS version
/// could have stored one) is rounded.
fn whole(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|n| n.round() as i64))
}

/// The usable entries of the cache file's text.
fn parse_entries(text: &str, now: i64) -> IndexMap<String, Entry> {
    let mut map = IndexMap::new();
    // An unreadable file, or one that holds no object: start empty.
    let Ok(Value::Object(raw)) = serde_json::from_str::<Value>(text) else {
        return map;
    };
    for (key, entry) in raw {
        let Some(at) = entry.get("at").and_then(whole) else {
            continue;
        };
        let value = match entry.get("value") {
            Some(Value::Null) => None,
            Some(number @ Value::Number(_)) => whole(number),
            _ => continue,
        };
        // Expired answers are dropped here, so the file does not keep every key ever asked.
        if now.saturating_sub(at) < SIZE_CACHE_TTL_MS {
            map.insert(key, Entry { value, at });
        }
    }
    map
}

impl Inner {
    async fn load(&self) -> &Mutex<State> {
        self.state
            .get_or_init(|| async {
                let entries = match &self.file {
                    Some(file) => match tokio::fs::read(file).await {
                        Ok(bytes) => parse_entries(&String::from_utf8_lossy(&bytes), (self.now)()),
                        // No cache yet.
                        Err(_) => IndexMap::new(),
                    },
                    None => IndexMap::new(),
                };
                Mutex::new(State {
                    entries,
                    inflight: HashMap::new(),
                    fetched_this_run: HashSet::new(),
                    timer: None,
                    timers: 0,
                })
            })
            .await
    }

    /// Write the entries as they are when it is this write's turn.
    fn write_now(&self) -> anyhow::Result<()> {
        let (Some(file), Some(state)) = (&self.file, self.state.get()) else {
            return Ok(());
        };
        let _turn = self.writing.lock();
        let text = serde_json::to_string(&state.lock().entries)?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut temp = file.as_os_str().to_owned();
        temp.push(format!(".{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, file)?;
        Ok(())
    }

    /// PORT-NOTE: on a blocking thread as a whole, so a caller that is dropped half-way cannot leave a write to the
    /// temp file running beside the next one.
    async fn write(self: &Arc<Self>) {
        if self.file.is_none() || self.state.get().is_none() {
            return;
        }
        let inner = self.clone();
        let written = crate::main_process::spawn_blocking(move || inner.write_now())
            .await
            .unwrap_or_else(|err| Err(err.into()));
        if let Err(err) = written {
            self.log.warn(format!(
                "install size cache: write failed: {}",
                describe_error(&err)
            ));
        }
    }

    fn schedule(self: &Arc<Self>, state: &mut State) {
        if self.file.is_none() || state.timer.is_some() {
            return;
        }
        state.timers += 1;
        let id = state.timers;
        let inner = self.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(WRITE_DELAY).await;
            {
                let Some(state) = inner.state.get() else {
                    return;
                };
                let mut state = state.lock();
                // A flush took this write over while the timer went off.
                if state.timer.as_ref().map(|(current, _)| *current) != Some(id) {
                    return;
                }
                state.timer = None;
            }
            inner.write().await;
        });
        state.timer = Some((id, task.abort_handle()));
    }

    /// Runs one fetch to its end and keeps its answer. `fallback`: the answer a refresh would replace.
    async fn run_fetch<F, Fut>(
        self: Arc<Self>,
        key: String,
        fetch: F,
        fallback: Option<Entry>,
    ) -> Result<Option<i64>, Arc<anyhow::Error>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<i64>>> + Send + 'static,
    {
        // A panic is a failure like any other: the key must not stay marked as running.
        let answer = catch_panic_async(async move { fetch().await })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the size lookup panicked")));
        let mut state = self.load().await.lock();
        state.inflight.remove(&key);
        match (answer, fallback) {
            (Ok(value), _) => {
                state.fetched_this_run.insert(key.clone());
                let at = (self.now)();
                state.entries.insert(key, Entry { value, at });
                self.schedule(&mut state);
                Ok(value)
            }
            (Err(_), Some(kept)) => {
                // Not asked again this run; the old answer keeps its age, so the next run tries again.
                state.fetched_this_run.insert(key);
                Ok(kept.value)
            }
            (Err(err), None) => Err(Arc::new(err)),
        }
    }
}

impl SizeCache {
    /// The cached answer for `key` while it is fresh, else `fetch`'s (stored unless it fails). Concurrent asks for
    /// one key share one fetch, which goes on when nobody awaits it any more.
    pub async fn get<F, Fut>(
        &self,
        key: &str,
        fetch: F,
        options: Option<SizeCacheGetOptions>,
    ) -> anyhow::Result<Option<i64>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Option<i64>>> + Send + 'static,
    {
        let options = options.unwrap_or_default();
        let state = self.inner.load().await;
        let running = {
            let mut state = state.lock();
            let hit = state.entries.get(key).copied();
            let age = hit.map_or(i64::MAX, |hit| (self.inner.now)().saturating_sub(hit.at));
            let refresh = options.refresh
                && !state.fetched_this_run.contains(key)
                && age >= SIZE_REFRESH_AGE_MS;
            let fresh = hit.filter(|_| age < SIZE_CACHE_TTL_MS);
            if let (Some(hit), false) = (fresh, refresh) {
                return Ok(hit.value);
            }
            match state.inflight.get(key) {
                Some(running) => running.clone(),
                None => {
                    // A refresh that fails keeps the answer it was refreshing: a store being down must not erase a
                    // known size. (`fresh` is only still here when this is a refresh.)
                    let task =
                        spawn_awaited(self.inner.clone().run_fetch(key.to_string(), fetch, fresh));
                    // The task takes itself out of `inflight`, for which it needs the lock held here.
                    let running = async move {
                        task.await
                            .unwrap_or_else(|err| Err(Arc::new(anyhow::Error::from(err))))
                    }
                    .boxed()
                    .shared();
                    state.inflight.insert(key.to_string(), running.clone());
                    running
                }
            }
        };
        running.await.map_err(rethrow)
    }

    /// Write pending changes now (on quit).
    pub async fn flush(&self) {
        if let Some(state) = self.inner.state.get() {
            if let Some((_, task)) = state.lock().timer.take() {
                task.abort();
            }
        }
        self.inner.write().await;
    }
}
