//! UI logger: everything goes to `tracing` with a `[playout:<scope>]` prefix, so the backend's style of scoping is
//! kept.
//!
//! PORT-NOTE: the original wrote to the DevTools console, which this UI does not have. Its methods took any number of
//! values; these take one message, so `log.warn('getSettings failed', err)` is
//! `log.warn(format_args!("getSettings failed: {err}"))`.

use std::fmt::Display;

/// A scoped logger (see [`create_log`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Log {
    scope: &'static str,
}

/// Create a scoped logger, e.g. `const LOG: Log = create_log("gamepad");`.
pub const fn create_log(scope: &'static str) -> Log {
    Log { scope }
}

impl Log {
    pub fn info(&self, message: impl Display) {
        tracing::info!("[playout:{}] {message}", self.scope);
    }

    pub fn warn(&self, message: impl Display) {
        tracing::warn!("[playout:{}] {message}", self.scope);
    }

    pub fn error(&self, message: impl Display) {
        tracing::error!("[playout:{}] {message}", self.scope);
    }
}
