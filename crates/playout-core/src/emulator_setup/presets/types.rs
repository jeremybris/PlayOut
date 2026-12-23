//! Contract of the fullscreen and controller presets (docs/emulator-setup.md, "Fullscreen and controllers"): each
//! emulator module turns on fullscreen and sets up an XInput/SDL game controller, leaving every other setting at the
//! emulator's default.

use std::path::PathBuf;

use async_trait::async_trait;
use futures::future::BoxFuture;

use crate::emulator_setup::types::Runner;
use crate::logger::Logger;

// PORT-NOTE: `startHidden(file, args, { cwd })` is one function type shared with the PCSX2 game list step, which
// declares it (`StartHidden`, `StartHiddenOptions`); it is re-exported here, where TypeScript declared it inline.
pub use crate::emulator_setup::pcsx2_game_list::{StartHidden, StartHiddenOptions};

/// A program started in the background by a preset (Ryujinx's default Config.json, PCSX2's -testconfig).
#[async_trait]
pub trait HiddenProcess: Send + Sync {
    /// Resolves with the exit code (`None` when killed or it could not start). May be awaited more than once.
    async fn exited(&self) -> Option<i32>;
    /// The process id (absent when it could not start).
    fn pid(&self) -> Option<u32> {
        None
    }
    /// Kill the process tree; resolves when it exited.
    async fn stop(&self);
    /// Ask the program to close (it saves and exits), killing it when it does not within 10 s.
    ///
    /// PORT-NOTE: optional in TypeScript, where callers wrote `(p.close ?? p.stop)()`; the default here is that
    /// fallback.
    async fn close(&self) {
        self.stop().await
    }
}

/// What every preset module gets (`ConfigureContext` plus the presets' own fields).
#[derive(Clone)]
pub struct PresetContext {
    /// The emulator's folder: <root>\<folder>.
    pub emu_dir: PathBuf,
    /// The data Emulation folder in use (Settings › Library › Emulation Folder; default <userData>\Emulation).
    pub data_dir: PathBuf,
    pub run: Runner,
    pub log: Logger,
    /// True when the presets were never applied to this emulator before. Fullscreen is only switched on then, so a
    /// user who later turns it off is not overridden.
    pub first_time: bool,
    /// The PRESETS_VERSION last applied to this emulator (`None`: never; 0: a first run that was deferred). A setting
    /// a later version brings is switched on when this is older than that version (big_picture.rs new_since), once.
    pub previous_version: Option<u32>,
    /// Start a program without a window and without waiting for it.
    pub start_hidden: StartHidden,
}

/// Thrown by a preset that cannot run now but should run again at the next launch (the emulator is running, a runtime
/// it needs is still missing): the service records no presets version for it and shows no notice.
///
/// Tell it apart with `err.downcast_ref::<PresetDeferredError>()`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PresetDeferredError {
    pub message: String,
}

impl PresetDeferredError {
    pub fn new(message: impl Into<String>) -> Self {
        PresetDeferredError {
            message: message.into(),
        }
    }
}

/// One emulator's presets; idempotent, merges into existing files. Fails with an error when they could not be applied
/// (a notice, retried next launch) or a [`PresetDeferredError`] to be retried silently.
pub type ApplyPresets = for<'a> fn(&'a PresetContext) -> BoxFuture<'a, anyhow::Result<()>>;
