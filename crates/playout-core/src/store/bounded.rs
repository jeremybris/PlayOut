//! Time-limited waits for the saves and disposes on the way out (port of `src/main/store/bounded.ts`).

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;

/// How a step that was given a time limit ended.
#[derive(Debug)]
pub enum Bounded<T> {
    /// `{ outcome: 'done', value }`
    Done { value: T },
    /// `{ outcome: 'failed', error }`
    Failed { error: anyhow::Error },
    /// `{ outcome: 'timed out' }`
    TimedOut,
}

impl<T> Bounded<T> {
    /// The original `outcome` string: 'done', 'failed' or 'timed out'.
    pub fn outcome(&self) -> &'static str {
        match self {
            Bounded::Done { .. } => "done",
            Bounded::Failed { .. } => "failed",
            Bounded::TimedOut => "timed out",
        }
    }

    /// The value of a step that finished in time.
    pub fn value(self) -> Option<T> {
        match self {
            Bounded::Done { value } => Some(value),
            _ => None,
        }
    }
}

/// Wait for `task`, but no longer than `ms`. Never fails and never hangs: a task that returns an error (or panics)
/// resolves as 'failed', one still running after `ms` as 'timed out' (it keeps running; only the wait ends). For the
/// saves and disposes on the way out (main_process.rs), where one step that never settles must not keep PlayOut
/// from closing.
///
/// PORT-NOTE: TS took a promise or a function returning one; a Rust future is lazy, so both are one future here. It
/// runs as its own tokio task, which is what lets it keep running after the wait ended (a future that is merely
/// dropped would stop in the middle of its write). A synchronous throw of the TS function is a panic of the task.
pub async fn bounded<T, F>(task: F, ms: u64) -> Bounded<T>
where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let running = crate::main_process::spawn_awaited(task);
    match tokio::time::timeout(Duration::from_millis(ms), running).await {
        Err(_) => Bounded::TimedOut,
        Ok(Ok(Ok(value))) => Bounded::Done { value },
        Ok(Ok(Err(error))) => Bounded::Failed { error },
        Ok(Err(join_error)) => Bounded::Failed {
            error: anyhow::anyhow!("{join_error}"),
        },
    }
}

/// A store that can report whether its save reached the disk (JsonStore and the stores built on it).
#[async_trait]
pub trait FlushableStore: Send + Sync {
    async fn try_flush(&self) -> bool;
}

/// Save every store, each within `ms`; resolves the names of those that were not saved in time (write failed, threw
/// or still writing). Never fails, so it is safe on the way out and in the last-resort error handler.
pub async fn flush_stores(
    stores: &IndexMap<String, Arc<dyn FlushableStore>>,
    ms: u64,
) -> Vec<String> {
    let waits = stores.values().map(|store| {
        let store = Arc::clone(store);
        bounded(async move { Ok(store.try_flush().await) }, ms)
    });
    let results = futures::future::join_all(waits).await;
    stores
        .keys()
        .zip(results)
        .filter(|(_, result)| !matches!(result, Bounded::Done { value: true }))
        .map(|(name, _)| name.clone())
        .collect()
}
