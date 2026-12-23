// Port of src/main/store/bounded.test.ts. Fake timers are tokio's paused clock.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use indexmap::IndexMap;

use super::bounded::{bounded, flush_stores, Bounded, FlushableStore};

async fn never<T>() -> T {
    futures::future::pending::<T>().await
}

#[tokio::test(start_paused = true)]
async fn resolves_the_value_of_a_task_that_finishes_in_time_and_leaves_no_timer_behind() {
    let started = tokio::time::Instant::now();
    let result = bounded(async { Ok(5) }, 1000).await;
    assert!(matches!(result, Bounded::Done { value: 5 }));
    assert_eq!(result.outcome(), "done");
    // No timer was waited for: the paused clock did not move.
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn gives_up_waiting_for_a_task_that_never_settles() {
    let waiting = tokio::spawn(bounded(never::<anyhow::Result<()>>(), 1000));
    tokio::time::sleep(Duration::from_millis(999)).await;
    assert!(!waiting.is_finished());
    tokio::time::sleep(Duration::from_millis(1)).await;
    let result = waiting.await.unwrap();
    assert!(matches!(result, Bounded::TimedOut));
    assert_eq!(result.outcome(), "timed out");
}

#[tokio::test(start_paused = true)]
async fn reports_a_rejection_or_a_synchronous_throw_as_failed_instead_of_rejecting() {
    let started = tokio::time::Instant::now();
    let rejected = bounded(async { Err::<(), _>(anyhow::anyhow!("disk full")) }, 1000).await;
    match rejected {
        Bounded::Failed { error } => assert_eq!(error.to_string(), "disk full"),
        other => panic!("expected failed, got {}", other.outcome()),
    }
    // The synchronous throw of the TS function: the task panics.
    let throws = true;
    let thrown = bounded(
        async move {
            if throws {
                panic!("disk full");
            }
            Ok(())
        },
        1000,
    )
    .await;
    assert_eq!(thrown.outcome(), "failed");
    assert_eq!(started.elapsed(), Duration::ZERO);
}

struct Saved(Arc<AtomicUsize>);
#[async_trait]
impl FlushableStore for Saved {
    async fn try_flush(&self) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }
}

struct NotSaved;
#[async_trait]
impl FlushableStore for NotSaved {
    async fn try_flush(&self) -> bool {
        false
    }
}

struct Hangs;
#[async_trait]
impl FlushableStore for Hangs {
    async fn try_flush(&self) -> bool {
        never().await
    }
}

struct Throws;
#[async_trait]
impl FlushableStore for Throws {
    async fn try_flush(&self) -> bool {
        panic!("broken")
    }
}

#[tokio::test(start_paused = true)]
async fn saves_every_store_and_names_the_ones_that_failed_threw_or_hung_within_the_limit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut stores: IndexMap<String, Arc<dyn FlushableStore>> = IndexMap::new();
    stores.insert("settings".into(), Arc::new(Saved(calls.clone())));
    stores.insert("library".into(), Arc::new(NotSaved));
    stores.insert("sessions".into(), Arc::new(Hangs));
    stores.insert("edits".into(), Arc::new(Throws));
    let waiting = tokio::spawn(async move { flush_stores(&stores, 3000).await });
    tokio::time::sleep(Duration::from_millis(2999)).await;
    assert!(!waiting.is_finished());
    tokio::time::sleep(Duration::from_millis(1)).await;
    let unsaved = waiting.await.unwrap();
    assert_eq!(unsaved, vec!["library", "sessions", "edits"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn resolves_at_once_when_every_store_saved() {
    let started = tokio::time::Instant::now();
    let mut stores: IndexMap<String, Arc<dyn FlushableStore>> = IndexMap::new();
    stores.insert("a".into(), Arc::new(Saved(Arc::new(AtomicUsize::new(0)))));
    assert_eq!(flush_stores(&stores, 3000).await, Vec::<String>::new());
    assert_eq!(started.elapsed(), Duration::ZERO);
}
