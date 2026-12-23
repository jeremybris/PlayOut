//! One suspend per process, however many parts of PlayOut want it paused. The overlay pauses the game it opens over
//! and Enhanced Sleep/Wake freezes the game when the screen locks: both can hit the same process at once (lock the
//! screen with the overlay open, or open the overlay right after waking). Windows counts suspends, so two of them
//! needed both resumes to arrive. Here the first owner suspends the process, a second one only joins, and the process
//! runs again when the last owner resumes it, in whichever order they do.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::overlay_logic::resume_settled;
use crate::native_host::native_ops::{NativeOps, PauseResult};

/// `NativeOps['pauseProcess']`: `(pid, pause, created)`.
pub type PauseProcess =
    Arc<dyn Fn(i64, bool, Option<i64>) -> BoxFuture<'static, PauseResult> + Send + Sync>;

/// The native host's own `pause_process` as a [`PauseProcess`].
pub fn pause_process_of(native: Arc<dyn NativeOps>) -> PauseProcess {
    Arc::new(move |pid, pause, created| {
        let native = native.clone();
        async move { native.pause_process(pid, pause, created).await }.boxed()
    })
}

/// Operations that run one at a time, in the order they were asked for (the TS `chain = chain.then(op)`).
///
/// PORT-NOTE: a JavaScript promise starts when it is made; a Rust future only when it is polled. [`OpChain::run`]
/// takes its place in the queue when it is called, so the order is the order of the calls as in the original, but
/// the caller must await (or spawn) what it returns. A future that is dropped gives its place up.
#[derive(Default)]
pub(crate) struct OpChain {
    tail: Mutex<Option<oneshot::Receiver<()>>>,
}

impl OpChain {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn run<T, F>(&self, op: F) -> impl Future<Output = T> + Send + 'static
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let (done, next) = oneshot::channel::<()>();
        let before = self.tail.lock().replace(next);
        async move {
            // Held until this future ends or is dropped: either way the next one may run.
            let _done = done;
            if let Some(before) = before {
                // An error is the sender dropped: the operation before this one is over.
                let _ = before.await;
            }
            op.await
        }
    }
}

struct Held {
    /// The process's start time, as the suspend reported it.
    created: i64,
    owners: HashSet<String>,
}

struct Inner {
    pause_process: PauseProcess,
    /// The processes PlayOut holds suspended, by PID.
    held: Mutex<HashMap<i64, Held>>,
    // One call at a time: two owners pausing the same process together must not both suspend it.
    chain: OpChain,
}

#[derive(Clone)]
pub struct PauseOwners {
    inner: Arc<Inner>,
}

impl Inner {
    async fn pause(&self, name: &str, pid: i64) -> PauseResult {
        {
            let mut held = self.held.lock();
            if let Some(entry) = held.get_mut(&pid) {
                // Already suspended for another owner: not a second time.
                entry.owners.insert(name.to_string());
                return PauseResult {
                    ok: true,
                    created: Some(entry.created),
                    error: None,
                };
            }
        }
        let result = (self.pause_process)(pid, true, None).await;
        // Without a start time the owner cannot tell this process from a later one: left to the owner, as before.
        if let Some(created) = result.created.filter(|c| result.ok && *c != 0) {
            self.held.lock().insert(
                pid,
                Held {
                    created,
                    owners: HashSet::from([name.to_string()]),
                },
            );
        }
        result
    }

    async fn resume(&self, name: &str, pid: i64, created: Option<i64>) -> PauseResult {
        let held_created = {
            let mut held = self.held.lock();
            match held.get_mut(&pid) {
                Some(entry) if entry.owners.contains(name) => {
                    if entry.owners.len() > 1 {
                        // Another owner still wants it paused: it runs again with that owner's resume.
                        entry.owners.remove(name);
                        return PauseResult {
                            ok: true,
                            created: Some(entry.created),
                            error: None,
                        };
                    }
                    Some(entry.created)
                }
                _ => None,
            }
        };
        let Some(held_created) = held_created else {
            // Not held for this owner (a record of the last run, or a pause the native host never answered): its
            // own resume.
            return (self.pause_process)(pid, false, created).await;
        };
        let result = (self.pause_process)(pid, false, Some(held_created)).await;
        // Unanswered: still held, so the owner's retry resumes it.
        if resume_settled(&result) {
            self.held.lock().remove(&pid);
        }
        result
    }
}

impl PauseOwners {
    /// `pause_process` for one owner ('overlay', 'sleep'); used exactly like the native call.
    pub fn owner(&self, name: &str) -> PauseProcess {
        let inner = self.inner.clone();
        let name = name.to_string();
        Arc::new(move |pid, pause_it, created| {
            let op = {
                let inner = inner.clone();
                let name = name.clone();
                async move {
                    if pause_it {
                        inner.pause(&name, pid).await
                    } else {
                        inner.resume(&name, pid, created).await
                    }
                }
            };
            inner.chain.run(op).boxed()
        })
    }
}

pub fn create_pause_owners(pause_process: PauseProcess) -> PauseOwners {
    PauseOwners {
        inner: Arc::new(Inner {
            pause_process,
            held: Mutex::new(HashMap::new()),
            chain: OpChain::new(),
        }),
    }
}
