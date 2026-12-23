//! Recompilations as the core reports them. The port of state/recomp.ts.
//!
//! Importing the module subscribed to 'recomp:progress' and 'recomp:changed': [`init`].

use std::cell::{Cell, RefCell};
use std::future::Future;

use indexmap::IndexMap;
use playout_shared::api::{ApiError, ApiResult};
use playout_shared::recomp::{RecompProgress, RecompProgressPhase};
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use tokio::sync::oneshot;

use crate::api_ctx;
use crate::i18n::t;
use crate::react::Unsubscribe;
use crate::store::{create, Shared, StoreApi};
use crate::window_local::WindowLocal;

/// Recompilations as the core reports them: installs / updates in progress ('recomp:progress', by entry id; a finished
/// one stays until replaced, so its warning or error can be shown), and a counter bumped on 'recomp:changed' that views
/// re-read their data on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecompState {
    pub progress: Shared<IndexMap<String, RecompProgress>>,
    pub version: u32,
}

pub static RECOMP_STORE: StoreApi<RecompState> = create(RecompState::default);

/// `useRecompStore(selector)`.
pub fn use_recomp_store<S: PartialEq + 'static>(
    selector: impl Fn(&RecompState) -> S + 'static,
) -> S {
    RECOMP_STORE.use_select(selector)
}

/// Whether an install / update of `id` is queued or running.
pub fn recomp_busy(p: Option<&RecompProgress>) -> bool {
    p.is_some_and(|p| {
        !matches!(
            p.phase,
            RecompProgressPhase::Done | RecompProgressPhase::Failed
        )
    })
}

/// Forget `id`'s last install / update report, so a warning or error from a version that has since been uninstalled is
/// not shown on it (the core drops its own copy on uninstall but sends no progress event for it).
pub fn clear_recomp_progress(id: &str) {
    RECOMP_STORE.set_state_if(|s| {
        if !s.progress.contains_key(id) {
            return false;
        }
        s.progress = s.progress.updated(|progress| {
            progress.shift_remove(id);
        });
        true
    });
}

/// The end `p` reports: `None` while the install / update still runs.
fn end_of(p: &RecompProgress) -> Option<ApiResult<RecompProgress>> {
    if recomp_busy(Some(p)) {
        return None;
    }
    Some(if p.phase == RecompProgressPhase::Done {
        Ok(p.clone())
    } else {
        Err(ApiError::new(
            p.message
                .clone()
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| t("state.recomp.notFinished")),
        ))
    })
}

/// Ends a store subscription when the wait it belongs to ends or is dropped.
struct StopOnDrop(Option<Unsubscribe>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop();
        }
    }
}

/// Settles when the install / update of `id` started after `before` (the report held when it was started, so an older
/// finished report is not taken for this one) finishes: `Ok` with the 'done' report, `Err` on 'failed' with the core's
/// message.
// PORT-NOTE: the original told the old report from a new one by object identity (`p === before`). Reports are values
// here, so a report counts as new when it differs from `before` at the call, or from the entry's previous report
// afterwards (an install always reports 'queued' first, so an equal 'done' of the new install still ends the wait). So
// call it before the install is asked for, not once that answered: a report equal to `before` that came in between would
// be taken for the old one.
// PORT-NOTE: a promise's body ran at the call, an `async fn` only runs at its first poll. This is a plain function that
// returns the future, so the store is watched from the call on, as in the original.
pub fn when_recomp_finished(
    id: &str,
    before: Option<&RecompProgress>,
) -> impl Future<Output = ApiResult<RecompProgress>> + 'static {
    let (tx, rx) = oneshot::channel::<ApiResult<RecompProgress>>();
    let current = RECOMP_STORE.with(|s| s.progress.get(id).cloned());
    let finished = current
        .as_ref()
        .filter(|p| before != Some(*p))
        .and_then(end_of);
    let stop = match finished {
        Some(end) => {
            let _ = tx.send(end);
            None
        }
        None => {
            let tx = RefCell::new(Some(tx));
            let id = id.to_string();
            Some(RECOMP_STORE.subscribe(move |s, prev| {
                let p = s.progress.get(&id);
                // Another entry's report, or the counter: `id`'s own report was looked at already.
                if p == prev.progress.get(&id) {
                    return;
                }
                let Some(end) = p.and_then(end_of) else {
                    return;
                };
                let tx = tx.borrow_mut().take();
                if let Some(tx) = tx {
                    let _ = tx.send(end);
                }
            }))
        }
    };
    let stop = StopOnDrop(stop);
    async move {
        let _stop = stop;
        // The sender lives in the subscription, which only ends with this future: it never goes away unsent.
        rx.await
            .unwrap_or_else(|_| Err(ApiError::new(t("state.recomp.notFinished"))))
    }
}

/// What importing the module did: follow the core's reports. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::RecompProgress, |event| {
        let PlayOutEvent::RecompProgress(p) = event else {
            return;
        };
        RECOMP_STORE.set_state(|s| {
            s.progress = s.progress.updated(|progress| {
                progress.insert(p.id.clone(), p.clone());
            });
        });
    });
    let _ = api_ctx::on(PlayOutEventName::RecompChanged, |_| {
        RECOMP_STORE.set_state(|s| s.version += 1);
    });
}
