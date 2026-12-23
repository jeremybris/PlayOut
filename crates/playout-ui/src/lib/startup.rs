//! The start-up sequence's isolated steps. The port of lib/startup.ts.

use std::any::Any;
use std::future::Future;

use anyhow::anyhow;
use playout_shared::panics::{catch_panic, catch_panic_async};

/// One step of a start-up sequence, isolated from the others: a step that fails is reported to `on_error` and answers
/// `None`, so the steps after it in the chain (and beside it in a join) still run. App's initial load uses it: a
/// failed streaming or library read must not skip the questions about kept disc images or the first-start host offer.
///
/// PORT-NOTE: a throw in the TypeScript is an `Err` here, or a panic (what a `TypeError` was): both are isolated, also
/// a panic of `on_error`.
pub async fn isolated_step<T, Fut>(
    label: &str,
    run: impl FnOnce() -> Fut,
    on_error: impl FnOnce(&str, &anyhow::Error),
) -> Option<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    // `run` itself is called inside the guarded future: it may fail before it returns one.
    let err = match catch_panic_async(async move { run().await }).await {
        Ok(Ok(value)) => return Some(value),
        Ok(Err(err)) => err,
        Err(panic) => anyhow!("{}", panic_text(panic.as_ref())),
    };
    // A reporter that panics must not break the isolation either.
    let _ = catch_panic(|| on_error(label, &err));
    None
}

/// The message a panic was raised with.
fn panic_text(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panicked".to_string())
}
