//! Values looked up on the internet, and the shared background work the service's status is built from (TS: a promise
//! kept in a variable: it runs on its own, and everyone who asks meanwhile waits for the same one).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;

use super::{Now, LOOKUP_RETRY_MS};
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited};

/// Work running in the background whose answer everyone waiting for it gets.
pub(super) type SharedWork<T> = Shared<BoxFuture<'static, T>>;

/// Starts `work` on its own (it goes on when nobody waits for it any more) and returns a handle its waiters share.
/// `lost`: the answer when the work cannot give one (the runtime is ending).
pub(super) fn start_shared<T: Clone + Send + Sync + 'static>(
    work: impl Future<Output = T> + Send + 'static,
    lost: T,
) -> SharedWork<T> {
    let handle = spawn_awaited(work);
    async move { handle.await.unwrap_or(lost) }.boxed().shared()
}

/// `work`, with a panic in it as an error: what kept its result (a running measure, a running lookup) is always
/// cleaned up after it.
pub(super) async fn guarded<T>(work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    catch_panic_async(work)
        .await
        .unwrap_or_else(|_| Err(anyhow!("internal error")))
}

/// `work`'s value, or `fallback` when it takes longer than `ms` (shared work goes on).
pub(super) async fn race_timeout<T>(work: impl Future<Output = T>, ms: u64, fallback: T) -> T {
    tokio::time::timeout(Duration::from_millis(ms), work)
        .await
        .unwrap_or(fallback)
}

/// Loads the value; it is given the one kept so far (`None` at first).
pub(super) type LookupLoad<T> =
    Arc<dyn Fn(Option<T>) -> BoxFuture<'static, anyhow::Result<T>> + Send + Sync>;

pub(super) struct LookupOptions<T> {
    pub max_age_ms: i64,
    /// How long this value is kept, when it differs from `max_age_ms` (a partial answer is asked again sooner).
    pub max_age_of: Option<fn(&T) -> i64>,
    pub now: Now,
    pub log: Logger,
    pub name: &'static str,
    /// A value known already, and when it was fetched.
    pub initial: Option<(T, i64)>,
    pub on_loaded: Option<Arc<dyn Fn(&T, i64) + Send + Sync>>,
}

struct LookupState<T> {
    value: Option<T>,
    at: i64,
    max_age: i64,
    failed_at: i64,
    pending: Option<SharedWork<Option<T>>>,
}

struct LookupInner<T> {
    load: LookupLoad<T>,
    max_age_ms: i64,
    max_age_of: Option<fn(&T) -> i64>,
    now: Now,
    log: Logger,
    name: &'static str,
    on_loaded: Option<Arc<dyn Fn(&T, i64) + Send + Sync>>,
    state: Mutex<LookupState<T>>,
}

/// A value looked up on the internet: kept for `max_age_ms`, refreshed in the background, never hammered.
pub(super) struct Lookup<T> {
    inner: Arc<LookupInner<T>>,
}

impl<T: Clone + Send + Sync + 'static> Lookup<T> {
    pub(super) fn new(load: LookupLoad<T>, options: LookupOptions<T>) -> Self {
        let (value, at) = match options.initial {
            Some((value, at)) => (Some(value), at),
            None => (None, 0),
        };
        Lookup {
            inner: Arc::new(LookupInner {
                load,
                max_age_ms: options.max_age_ms,
                max_age_of: options.max_age_of,
                now: options.now,
                log: options.log,
                name: options.name,
                on_loaded: options.on_loaded,
                state: Mutex::new(LookupState {
                    value,
                    at,
                    max_age: options.max_age_ms,
                    failed_at: 0,
                    pending: None,
                }),
            }),
        }
    }

    fn fresh(&self, state: &LookupState<T>) -> bool {
        state.at > 0 && (self.inner.now)() - state.at < state.max_age
    }

    /// The refresh running now, or a new one. It cannot end before it is kept: it needs the lock its caller holds.
    fn refresh(&self, state: &mut LookupState<T>) -> SharedWork<Option<T>> {
        if let Some(pending) = &state.pending {
            return pending.clone();
        }
        let inner = self.inner.clone();
        let previous = state.value.clone();
        let work = async move {
            let loaded = guarded(async { (inner.load)(previous).await }).await;
            let now = (inner.now)();
            match loaded {
                Ok(value) => {
                    {
                        let mut state = inner.state.lock();
                        state.value = Some(value.clone());
                        state.at = now;
                        state.max_age = inner.max_age_of.map_or(inner.max_age_ms, |of| of(&value));
                        state.pending = None;
                    }
                    if let Some(on_loaded) = &inner.on_loaded {
                        on_loaded(&value, now);
                    }
                    Some(value)
                }
                Err(err) => {
                    inner
                        .log
                        .warn(format!("{}: lookup failed: {err}", inner.name));
                    let mut state = inner.state.lock();
                    state.failed_at = now;
                    state.pending = None;
                    state.value.clone()
                }
            }
        };
        let pending = start_shared(work, state.value.clone());
        state.pending = Some(pending.clone());
        pending
    }

    /// The value, waiting at most `wait_ms` for a refresh when it is stale (then the stale value or `None`).
    pub(super) async fn get(&self, wait_ms: u64) -> Option<T> {
        let (pending, last) = {
            let mut state = self.inner.state.lock();
            if self.fresh(&state) {
                return state.value.clone();
            }
            if state.pending.is_none()
                && state.failed_at > 0
                && (self.inner.now)() - state.failed_at < LOOKUP_RETRY_MS
            {
                return state.value.clone();
            }
            (self.refresh(&mut state), state.value.clone())
        };
        if wait_ms == 0 {
            return last;
        }
        race_timeout(pending, wait_ms, last).await
    }

    /// The value, waiting for a refresh when it is stale (actions); the stale value or `None` when that fails.
    pub(super) async fn current(&self) -> Option<T> {
        let pending = {
            let mut state = self.inner.state.lock();
            if self.fresh(&state) {
                return state.value.clone();
            }
            self.refresh(&mut state)
        };
        pending.await
    }
}
