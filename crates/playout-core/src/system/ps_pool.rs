// A small pool of PowerShell workers for long scripts (the Upgrade menu's game folder measures): each script gets a
// worker of its own, so a measure of a huge game (minutes) never makes another game's measure wait behind it. At most
// `size` run at once (each is a powershell.exe); more wait for the first free worker. A worker left idle for `idle_ms`
// is ended (the next script starts a new one). Timeouts work as in ps_worker (the worker running the script is
// restarted), and dispose ends every worker and refuses the scripts still waiting.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use super::ps_worker::{PsError, PsErrorCode, PsRunOptions, PsRunner, PsWorker};

/// What the pool needs of a worker: a [`PsWorker`] in the app, a fake in tests.
pub trait PoolWorker: PsRunner {
    /// Ends the process; a script running on it fails with code 'disposed'.
    fn dispose(&self);
}

impl PoolWorker for PsWorker {
    fn dispose(&self) {
        PsWorker::dispose(self);
    }
}

pub struct PsPoolOptions<W: PoolWorker + 'static> {
    /// How many scripts may run at once (each in its own powershell.exe).
    pub size: usize,
    /// Makes a worker (create_ps_worker in the app; a fake in tests).
    pub create: Arc<dyn Fn() -> W + Send + Sync>,
    /// An idle worker is ended after this long (default one minute).
    pub idle_ms: Option<u64>,
}

struct Slot {
    id: u64,
    worker: Arc<dyn PoolWorker>,
    busy: bool,
    idle_timer: Option<AbortHandle>,
}

impl Slot {
    /// Stop counting the idle time down.
    fn clear_idle(&mut self) {
        if let Some(timer) = self.idle_timer.take() {
            timer.abort();
        }
    }
}

struct Job {
    script: String,
    options: Option<PsRunOptions>,
    reply: oneshot::Sender<anyhow::Result<Value>>,
}

#[derive(Default)]
struct PoolState {
    slots: Vec<Slot>,
    waiting: VecDeque<Job>,
    next_id: u64,
    disposed: bool,
}

struct Pool {
    size: usize,
    idle_ms: u64,
    create: Box<dyn Fn() -> Arc<dyn PoolWorker> + Send + Sync>,
    state: Mutex<PoolState>,
}

pub struct PsPool {
    pool: Arc<Pool>,
}

const DEFAULT_IDLE_MS: u64 = 60_000;

pub fn create_ps_pool<W: PoolWorker + 'static>(options: PsPoolOptions<W>) -> PsPool {
    let create = options.create;
    PsPool {
        pool: Arc::new(Pool {
            size: options.size.max(1),
            idle_ms: options.idle_ms.unwrap_or(DEFAULT_IDLE_MS),
            create: Box::new(move || Arc::new(create())),
            state: Mutex::default(),
        }),
    }
}

fn pool_disposed() -> anyhow::Error {
    PsError::new(PsErrorCode::Disposed, "PowerShell pool disposed").into()
}

impl Pool {
    /// A free worker now: an idle one, else a new one while fewer than `size` exist; `None` when all are busy.
    fn free_slot(&self, state: &mut PoolState) -> Option<u64> {
        if let Some(idle) = state.slots.iter().find(|slot| !slot.busy) {
            return Some(idle.id);
        }
        if state.slots.len() >= self.size {
            return None;
        }
        let id = state.next_id;
        state.next_id += 1;
        state.slots.push(Slot {
            id,
            worker: (self.create)(),
            busy: false,
            idle_timer: None,
        });
        Some(id)
    }

    /// Start a script on a slot. It runs to its end (or its timeout) whether or not the caller still waits.
    fn run_on(self: &Arc<Self>, state: &mut PoolState, id: u64, job: Job) {
        let Some(slot) = state.slots.iter_mut().find(|slot| slot.id == id) else {
            let _ = job.reply.send(Err(pool_disposed()));
            return;
        };
        slot.clear_idle();
        slot.busy = true;
        let worker = slot.worker.clone();
        let pool = self.clone();
        tokio::spawn(async move {
            // A run that panics fails its script only, and the slot is free again (TS `finally`).
            let answer = crate::main_process::caught(worker.run(&job.script, job.options)).await;
            pool.release(id);
            let _ = job.reply.send(answer);
        });
    }

    /// The script ended on the slot: the next waiting script takes it, else it waits idle for a while.
    fn release(self: &Arc<Self>, id: u64) {
        let mut state = self.state.lock();
        if state.disposed {
            return;
        }
        if let Some(next) = state.waiting.pop_front() {
            self.run_on(&mut state, id, next);
            return;
        }
        let Some(slot) = state.slots.iter_mut().find(|slot| slot.id == id) else {
            return;
        };
        slot.busy = false;
        let pool = Arc::downgrade(self);
        let idle = Duration::from_millis(self.idle_ms);
        let timer = tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            if let Some(pool) = pool.upgrade() {
                pool.end_idle(id);
            }
        });
        slot.idle_timer = Some(timer.abort_handle());
    }

    fn end_idle(&self, id: u64) {
        let ended = {
            let mut state = self.state.lock();
            let index = state
                .slots
                .iter()
                .position(|slot| slot.id == id && !slot.busy);
            index.map(|index| state.slots.remove(index))
        };
        if let Some(slot) = ended {
            slot.worker.dispose();
        }
    }
}

#[async_trait]
impl PsRunner for PsPool {
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.pool.state.lock();
            if state.disposed {
                return Err(pool_disposed());
            }
            let job = Job {
                script: script.to_string(),
                options,
                reply,
            };
            match self.pool.free_slot(&mut state) {
                Some(id) => self.pool.run_on(&mut state, id, job),
                None => state.waiting.push_back(job),
            }
        }
        // The other end only goes away unanswered when the runtime itself ends.
        answer.await.unwrap_or_else(|_| Err(pool_disposed()))
    }
}

impl PsPool {
    /// Ends every worker; scripts still waiting fail with code 'disposed'.
    pub fn dispose(&self) {
        let (waiting, slots) = {
            let mut state = self.pool.state.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            (
                std::mem::take(&mut state.waiting),
                std::mem::take(&mut state.slots),
            )
        };
        for job in waiting {
            let _ = job.reply.send(Err(pool_disposed()));
        }
        for mut slot in slots {
            slot.clear_idle();
            slot.worker.dispose();
        }
    }
}
