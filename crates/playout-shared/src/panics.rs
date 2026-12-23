//! `try { ... } catch (err) { ... }` around code that may panic (what a `TypeError` was in the original).
//!
//! PlayOut's panic hook (`playout_core::main_process::install_fatal_handlers`) ends the program on a panic nothing
//! caught, as the original's `uncaughtException` handler did. A hook runs before the panic is caught, so it cannot
//! see that a plain `std::panic::catch_unwind` is about to catch it. Code that stands for a `catch` of the original
//! therefore uses the functions here: they mark the thread, and the hook leaves such a panic to them ([`is_caught`]).

use std::any::Any;
use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::OnceLock;
use std::task::Poll;

thread_local! {
    /// How many [`catch_panic`] / [`catch_panic_async`] calls this thread is inside of.
    static CATCHING: Cell<u32> = const { Cell::new(0) };
}

/// See [`set_caught_elsewhere`].
static CAUGHT_ELSEWHERE: OnceLock<fn() -> bool> = OnceLock::new();

/// `try { run() } catch (panic) { ... }`: a panic inside `run` is left to the caller.
pub fn catch_panic<R>(run: impl FnOnce() -> R) -> Result<R, Box<dyn Any + Send>> {
    struct Inside;
    impl Drop for Inside {
        fn drop(&mut self) {
            CATCHING.with(|depth| depth.set(depth.get() - 1));
        }
    }
    CATCHING.with(|depth| depth.set(depth.get() + 1));
    let _inside = Inside;
    catch_unwind(AssertUnwindSafe(run))
}

/// [`catch_panic`] for a future: `task.catch(...)`.
///
/// Only what runs inside `task` itself is covered: work it hands to another task or thread is on its own there.
pub async fn catch_panic_async<F: Future>(task: F) -> Result<F::Output, Box<dyn Any + Send>> {
    let mut task = Box::pin(task);
    poll_fn(move |cx| match catch_panic(|| task.as_mut().poll(cx)) {
        Ok(Poll::Ready(value)) => Poll::Ready(Ok(value)),
        Ok(Poll::Pending) => Poll::Pending,
        Err(panic) => Poll::Ready(Err(panic)),
    })
    .await
}

/// `task`, with a panic in it as its error: for `task.catch(err => log(err))`, where both ends are told the same way.
pub async fn caught<T>(task: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
    catch_panic_async(task)
        .await
        .unwrap_or_else(|panic| Err(anyhow::anyhow!(panic_text(&*panic))))
}

/// `try { return await task } finally { done() }`: `done` runs when `task` is over, also by a panic (which then goes
/// on). A task that is dropped before its end does not get to `done`, as code after an `.await` does not.
pub async fn finally<F: Future>(task: F, done: impl FnOnce()) -> F::Output {
    let ended = catch_panic_async(task).await;
    done();
    match ended {
        Ok(value) => value,
        Err(panic) => rethrow(panic),
    }
}

/// `throw err` of a caught panic, for whoever called. `resume_unwind` alone never runs the panic hook: a panic nobody
/// around catches would end its task without a word. Here such a panic is an uncaught one again.
pub fn rethrow(panic: Box<dyn Any + Send>) -> ! {
    if is_caught() {
        resume_unwind(panic)
    }
    panic!("{}", panic_text(&*panic))
}

/// What a caught panic carried, as text.
pub fn panic_text(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".to_string())
}

/// Whether a panic on this thread, now, would be caught by whoever is responsible for it. For the panic hook.
pub fn is_caught() -> bool {
    CATCHING.try_with(|depth| depth.get() > 0).unwrap_or(false)
        || CAUGHT_ELSEWHERE.get().is_some_and(|caught| caught())
}

/// Tell [`is_caught`] of a library that catches panics of PlayOut's code itself: `caught` answers whether this thread
/// is inside such a call. It is asked from the panic hook, so it must not panic. The first call counts.
pub fn set_caught_elsewhere(caught: fn() -> bool) {
    let _ = CAUGHT_ELSEWHERE.set(caught);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_is_marked_as_caught_only_while_a_catch_is_around_it() {
        assert!(!is_caught());
        assert_eq!(catch_panic(is_caught).ok(), Some(true));
        let nested = catch_panic(|| {
            let failed = catch_panic::<()>(|| panic!("inner")).expect_err("it panics");
            (panic_text(&*failed), is_caught())
        });
        assert_eq!(nested.ok(), Some(("inner".to_string(), true)));
        assert!(!is_caught());
        let failed = catch_panic::<()>(|| panic!("number {}", 7)).expect_err("it panics");
        assert_eq!(panic_text(&*failed), "number 7");
        assert!(!is_caught());
    }

    #[tokio::test]
    async fn a_future_is_marked_while_it_runs_and_not_while_it_waits() {
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let task = catch_panic_async(async move {
            let before = is_caught();
            let _ = wait.await;
            assert!(before && is_caught());
            panic!("late");
        });
        let other = async move {
            // The task waits: what else runs on this thread is not covered by its catch.
            assert!(!is_caught());
            let _ = go.send(());
        };
        let (failed, ()) = futures::join!(task, other);
        let failed = failed.map(|()| ()).expect_err("it panics");
        assert_eq!(panic_text(&*failed), "late");
        assert!(!is_caught());
    }

    #[tokio::test]
    async fn finally_runs_its_end_before_a_panic_goes_on() {
        let ends = Cell::new(0);
        assert_eq!(finally(async { 5 }, || ends.set(ends.get() + 1)).await, 5);
        assert_eq!(ends.get(), 1);
        let failed = catch_panic_async(finally(
            async {
                tokio::task::yield_now().await;
                panic!("midway")
            },
            || ends.set(ends.get() + 1),
        ))
        .await;
        let failed = failed.map(|()| ()).expect_err("it panics");
        assert_eq!(panic_text(&*failed), "midway");
        assert_eq!(ends.get(), 2);
    }

    #[tokio::test]
    async fn caught_gives_a_failure_and_a_panic_as_the_error() {
        assert_eq!(caught(async { Ok(1) }).await.ok(), Some(1));
        let failed = caught::<()>(async { Err(anyhow::anyhow!("no")) }).await;
        assert_eq!(failed.unwrap_err().to_string(), "no");
        let panicked = caught::<()>(async { panic!("boom") }).await;
        assert_eq!(panicked.unwrap_err().to_string(), "boom");
    }
}
