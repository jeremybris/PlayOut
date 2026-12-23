//! The test set-up of the UI crate: what `vitest` with `vi.useFakeTimers()` and a jsdom window was.
//!
//! [`ui_test`] runs an async test body inside a window of its own: a headless Dioxus `VirtualDom` (so stores,
//! window-locals, `rt::set_timeout`, `rt::spawn_detached`, `api_ctx::on` and hooks behave as in the app) on a
//! current-thread tokio runtime whose clock is **paused**: `rt::sleep_ms(n).await` / `tokio::time::advance(..).await`
//! is `vi.advanceTimersByTime(n)`, and time only moves when the test waits.
//!
//! ```ignore
//! #[test]
//! fn the_held_toasts_are_released_after_the_hold() {
//!     ui_test(async {
//!         hold_event_toasts(None);
//!         show_event_toast(Some(EventToast { text: "x".into(), ..Default::default() }));
//!         assert!(UI_STORE.get_state().toasts.is_empty());
//!         advance(EVENT_TOAST_HOLD_MAX_MS).await;
//!         assert_eq!(UI_STORE.get_state().toasts.len(), 1);
//!     });
//! }
//! ```
//!
//! There is no DOM: `dom::*` writes do nothing and reads answer `None` (see `dom`'s documentation). A test that
//! needs a real layout cannot run here; list it in the not-ported notes, as PORTING.md says.
//!
//! Pure functions need none of this: test them with a plain `#[test]`.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;
use std::time::Duration;

use dioxus::core::{Element, NoOpMutations, ScopeId, VNode, VirtualDom};

fn empty_root() -> Element {
    VNode::empty()
}

/// Run `body` inside a fresh window (see the module documentation). Panics in the body fail the test.
pub fn ui_test<F>(body: F)
where
    F: Future<Output = ()> + 'static,
{
    ui_test_with_root(empty_root, body)
}

/// [`ui_test`] with a root component of the test's own: its hooks run (and re-run on updates) while the body waits,
/// so a hook can be tested by a component that calls it and records what it returned (what `renderHook` did).
pub fn ui_test_with_root<F>(root: fn() -> Element, body: F)
where
    F: Future<Output = ()> + 'static,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a tokio runtime for the test");
    runtime.block_on(async move {
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let done = Rc::new(Cell::new(false));
        {
            let done = done.clone();
            dom.in_scope(ScopeId::ROOT, || {
                dioxus::core::spawn(async move {
                    body.await;
                    done.set(true);
                    // `wait_for_work` only returns for a render that is due: ask for one, so the loop below ends.
                    dioxus::core::needs_update_any(ScopeId::ROOT);
                })
            });
        }
        while !done.get() {
            // Tasks, timers and effects run in here; a render that became due is done right after.
            dom.wait_for_work().await;
            dom.render_immediate(&mut NoOpMutations);
        }
        // Dropped inside the runtime: the window's values may hold tokio timers.
        drop(dom);
    });
}

/// `vi.advanceTimersByTime(ms)`: let `ms` milliseconds pass, running every timer and task that becomes due.
pub async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    settle().await;
}

/// Let every task that is ready now run (`await Promise.resolve()` a few times, `vi.runAllTicks()`): use it after
/// starting something that completes without waiting for the clock.
pub async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;

    #[test]
    fn the_body_runs_in_a_window_with_a_paused_clock() {
        let ran = Rc::new(Cell::new(false));
        let seen = ran.clone();
        ui_test(async move {
            assert!(rt::has_runtime());
            let started = tokio::time::Instant::now();
            advance(60_000).await;
            assert_eq!(started.elapsed(), Duration::from_millis(60_000));
            seen.set(true);
        });
        assert!(ran.get());
    }

    #[test]
    fn detached_tasks_run_while_the_body_waits() {
        ui_test(async {
            let done = Rc::new(Cell::new(false));
            {
                let done = done.clone();
                rt::spawn_detached(async move {
                    rt::sleep_ms(10).await;
                    done.set(true);
                });
            }
            assert!(!done.get());
            advance(10).await;
            assert!(done.get());
        });
    }
}
