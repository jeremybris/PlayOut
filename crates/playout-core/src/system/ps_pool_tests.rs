// Port of src/main/system/ps-pool.test.ts.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::ps_pool::{create_ps_pool, PoolWorker, PsPool, PsPoolOptions};
use super::ps_worker::{PsError, PsErrorCode, PsRunOptions, PsRunner};

type Answer = oneshot::Sender<anyhow::Result<Value>>;

fn disposed() -> anyhow::Error {
    PsError::new(PsErrorCode::Disposed, "disposed").into()
}

#[derive(Default)]
struct FakesState {
    /// Whether each worker made so far was disposed.
    made: Vec<bool>,
    started: Vec<String>,
    /// The worker each unanswered script runs on, and where its answer goes.
    pending: HashMap<String, (usize, Answer)>,
}

/// Fake workers: each script waits until the test answers it (by script text), like a slow folder walk.
#[derive(Clone, Default)]
struct Fakes(Arc<Mutex<FakesState>>);

struct FakeWorker {
    index: usize,
    fakes: Fakes,
}

#[async_trait]
impl PsRunner for FakeWorker {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.fakes.0.lock();
            if state.made[self.index] {
                return Err(disposed());
            }
            state.started.push(script.to_string());
            state
                .pending
                .insert(script.to_string(), (self.index, reply));
        }
        answer.await.unwrap_or_else(|_| Err(disposed()))
    }
}

impl PoolWorker for FakeWorker {
    fn dispose(&self) {
        let mut state = self.fakes.0.lock();
        state.made[self.index] = true;
        // A dropped sender rejects its script as disposed.
        state.pending.retain(|_, (index, _)| *index != self.index);
    }
}

impl Fakes {
    fn pool(&self, size: usize, idle_ms: Option<u64>) -> Arc<PsPool> {
        let fakes = self.clone();
        Arc::new(create_ps_pool(PsPoolOptions {
            size,
            idle_ms,
            create: Arc::new(move || {
                let mut state = fakes.0.lock();
                state.made.push(false);
                FakeWorker {
                    index: state.made.len() - 1,
                    fakes: fakes.clone(),
                }
            }),
        }))
    }

    fn made(&self) -> Vec<bool> {
        self.0.lock().made.clone()
    }

    fn started(&self) -> Vec<String> {
        self.0.lock().started.clone()
    }

    fn answer(&self, script: &str, value: Value) {
        let pending = self.0.lock().pending.remove(script);
        if let Some((_, reply)) = pending {
            let _ = reply.send(Ok(value));
        }
    }
}

/// Let everything that can run do so.
async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

/// `pool.run(script)`: started now, awaited later.
async fn run(pool: &Arc<PsPool>, script: &'static str) -> JoinHandle<anyhow::Result<Value>> {
    let pool = pool.clone();
    let running = tokio::spawn(async move { pool.run(script, None).await });
    settle().await;
    running
}

async fn value(running: JoinHandle<anyhow::Result<Value>>) -> Value {
    running.await.expect("the task").expect("an answer")
}

async fn error_code(running: JoinHandle<anyhow::Result<Value>>) -> PsErrorCode {
    let err = running.await.expect("the task").expect_err("a rejection");
    err.downcast_ref::<PsError>().expect("a PsError").code
}

// describe('createPsPool')

#[tokio::test]
async fn runs_a_short_script_beside_a_long_one_no_waiting_behind_another_games_measure() {
    let f = Fakes::default();
    let pool = f.pool(2, None);
    let long = run(&pool, "huge game").await;
    let short = run(&pool, "small game").await;
    assert_eq!(f.started(), ["huge game", "small game"]);
    f.answer("small game", json!(1));
    assert_eq!(value(short).await, json!(1));
    f.answer("huge game", json!(2));
    assert_eq!(value(long).await, json!(2));
    assert_eq!(f.made().len(), 2);
    pool.dispose();
}

#[tokio::test]
async fn queues_past_its_size_and_hands_the_first_free_worker_to_the_next_script() {
    let f = Fakes::default();
    let pool = f.pool(1, None);
    let a = run(&pool, "a").await;
    let b = run(&pool, "b").await;
    assert_eq!(f.started(), ["a"]);
    f.answer("a", json!("A"));
    assert_eq!(value(a).await, json!("A"));
    settle().await;
    assert_eq!(f.started(), ["a", "b"]);
    f.answer("b", json!("B"));
    assert_eq!(value(b).await, json!("B"));
    assert_eq!(f.made().len(), 1);
    pool.dispose();
}

#[tokio::test(start_paused = true)]
async fn ends_idle_workers_after_a_while() {
    let f = Fakes::default();
    let pool = f.pool(2, Some(1000));
    let a = run(&pool, "a").await;
    f.answer("a", json!(1));
    value(a).await;
    tokio::time::sleep(Duration::from_millis(1001)).await;
    settle().await;
    assert_eq!(f.made(), [true]);
    // The next script starts a new worker.
    let b = run(&pool, "b").await;
    assert_eq!(f.made().len(), 2);
    f.answer("b", json!(2));
    assert_eq!(value(b).await, json!(2));
    pool.dispose();
}

#[tokio::test]
async fn dispose_stops_running_and_waiting_scripts() {
    let f = Fakes::default();
    let pool = f.pool(1, None);
    let running = run(&pool, "a").await;
    let queued = run(&pool, "b").await;
    pool.dispose();
    assert_eq!(error_code(running).await, PsErrorCode::Disposed);
    assert_eq!(error_code(queued).await, PsErrorCode::Disposed);
    let late = run(&pool, "c").await;
    assert_eq!(error_code(late).await, PsErrorCode::Disposed);
}
