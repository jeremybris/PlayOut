// Media batcher (docs/ARCHITECTURE.md §4.6 "Art pipeline", "Library writes"): landed art is written through
// `library.set_media_batch` at most once per `interval_ms`, with the first item of a quiet period written at once
// (so the first cover of a run is visible without waiting for the window to close), so the UI sees ~4
// `library:changed` a second during a 3,000-game run instead of one per image. There is no item cap: the local
// stage lands ~1,000 covers a second and a cap would flush every few milliseconds, which the UI's trailing
// debounce never gets to act on. `has` answers "pending but not yet flushed", which is what keeps the full lane
// from downloading a kind the cover lane just landed. Negative items (`missing`) ride the same flushes.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Mutex, ReentrantMutex};
use playout_shared::types::MediaKind;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::services::library_service::MediaBatchItem;

/// Called with the items a flush wrote.
pub type OnFlush = Arc<dyn Fn(&[MediaBatchItem]) + Send + Sync>;

#[derive(Clone, Default)]
pub struct MediaBatcherOptions {
    pub interval_ms: Option<u64>,
    /// Flush when this many items are pending even inside the interval; unbounded by default (tests only).
    pub max_items: Option<usize>,
    /// Called after every flush that wrote something (the metadata service rides its progress event on it).
    pub on_flush: Option<OnFlush>,
}

const DEFAULT_INTERVAL_MS: u64 = 250;

/// What the batcher writes through: `LibraryService::set_media_batch` or a wrapper around it (any closure).
pub trait MediaBatchSink: Send + Sync {
    fn set_media_batch(&self, items: &[MediaBatchItem]);
}

impl<F: Fn(&[MediaBatchItem]) + Send + Sync> MediaBatchSink for F {
    fn set_media_batch(&self, items: &[MediaBatchItem]) {
        self(items)
    }
}

#[derive(Default)]
struct State {
    items: Vec<MediaBatchItem>,
    keys: HashSet<(String, MediaKind)>,
    /// Keys of the batch being written this moment.
    writing: HashSet<(String, MediaKind)>,
    timer: Option<JoinHandle<()>>,
    disposed: bool,
    last_flush_at: Option<Instant>,
}

struct Inner {
    library: Arc<dyn MediaBatchSink>,
    interval: Duration,
    max_items: usize,
    on_flush: Option<OnFlush>,
    /// Held for a whole flush so batches reach the library in the order they were taken; re-entrant, because
    /// `on_flush` may add an item.
    write: ReentrantMutex<()>,
    state: Mutex<State>,
}

pub struct MediaBatcher {
    inner: Arc<Inner>,
}

pub fn create_media_batcher(
    library: Arc<dyn MediaBatchSink>,
    options: Option<MediaBatcherOptions>,
) -> MediaBatcher {
    let options = options.unwrap_or_default();
    MediaBatcher {
        inner: Arc::new(Inner {
            library,
            interval: Duration::from_millis(options.interval_ms.unwrap_or(DEFAULT_INTERVAL_MS)),
            max_items: options.max_items.unwrap_or(usize::MAX).max(1),
            on_flush: options.on_flush,
            write: ReentrantMutex::new(()),
            state: Mutex::new(State::default()),
        }),
    }
}

/// The landed URL of an item (`if (item.url)`: an empty one is none).
fn has_url(item: &MediaBatchItem) -> bool {
    item.url.as_deref().is_some_and(|url| !url.is_empty())
}

impl Inner {
    fn flush(&self) {
        let _write = self.write.lock();
        let batch = {
            let mut state = self.state.lock();
            if let Some(timer) = state.timer.take() {
                timer.abort();
            }
            if state.items.is_empty() {
                return;
            }
            state.last_flush_at = Some(Instant::now());
            // PORT-NOTE: the TS cleared the keys and wrote the library in one turn of the event loop. Here another
            // thread could ask `has` between the two and download the art again, so the keys answer until written.
            state.writing = std::mem::take(&mut state.keys);
            std::mem::take(&mut state.items)
        };
        self.library.set_media_batch(&batch);
        self.state.lock().writing.clear();
        if let Some(on_flush) = &self.on_flush {
            on_flush(&batch);
        }
    }
}

impl MediaBatcher {
    pub fn add(&self, item: MediaBatchItem) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            if has_url(&item) {
                // A later item for the same game and kind replaces the earlier one (the fallback chain landed a better
                // file).
                if !state.keys.insert((item.game_id.clone(), item.kind)) {
                    state.items.retain(|i| {
                        !has_url(i) || i.game_id != item.game_id || i.kind != item.kind
                    });
                }
            }
            state.items.push(item);
            let now = Instant::now();
            // When the interval since the last flush ends; `None` when it has (or nothing was flushed yet).
            let due = state
                .last_flush_at
                .map(|at| at + inner.interval)
                .filter(|due| *due > now);
            if let Some(due) =
                due.filter(|_| !state.disposed && state.items.len() < inner.max_items)
            {
                if state.timer.is_some() {
                    return;
                }
                // Outside a runtime no timer can run, so the item is written at once below.
                if let Ok(runtime) = Handle::try_current() {
                    let inner = Arc::clone(inner);
                    state.timer = Some(runtime.spawn(async move {
                        tokio::time::sleep_until(due).await;
                        inner.flush();
                    }));
                    return;
                }
            }
        }
        inner.flush();
    }

    /// True while a landed file for this game and kind is waiting for the next flush (negative items never count).
    pub fn has(&self, game_id: &str, kind: MediaKind) -> bool {
        let key = (game_id.to_string(), kind);
        let state = self.inner.state.lock();
        state.keys.contains(&key) || state.writing.contains(&key)
    }

    /// Write everything pending now (dispose, the end of a run, a caller about to read the game back).
    pub fn flush(&self) {
        self.inner.flush();
    }

    /// Flush and stop the timer; later `add`s are written immediately.
    pub fn dispose(&self) {
        self.inner.state.lock().disposed = true;
        self.inner.flush();
    }

    pub fn pending(&self) -> usize {
        self.inner.state.lock().items.len()
    }
}
