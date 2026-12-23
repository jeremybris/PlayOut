//! Test helpers for the frontend-style presets (mGBA, Flycast, PPSSPP, RetroArch, MAME, Model 2, ScummVM): a real
//! temp folder and a context whose runner and start_hidden must never be called.
#![cfg(test)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::FutureExt;

use super::types::{HiddenProcess, PresetContext, StartHidden};
use crate::emulator_setup::types::Runner;
use crate::logger::Logger;

pub struct PresetFixture {
    pub dir: PathBuf,
    /// How often the context's runner was called (`expect(ctx.run).not.toHaveBeenCalled()`); it always fails.
    pub run_calls: Arc<AtomicUsize>,
    // Removes the folder when a test fails before `cleanup`.
    _tmp: tempfile::TempDir,
}

impl PresetFixture {
    /// `previous_version` defaults to none for a first-time run, else 3 (the current presets already applied).
    ///
    /// PORT-NOTE: the TypeScript context carried a spied logger; `Logger` is a concrete type here, so the context
    /// gets a silent one. A test that asks what was logged puts `service_tests::capture_logs`'s logger in its place.
    pub fn ctx(&self, first_time: bool, previous_version: Option<u32>) -> PresetContext {
        let calls = self.run_calls.clone();
        let run: Runner = Arc::new(move |_file, _args, _options| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(anyhow::anyhow!("run must not be called")) }.boxed()
        });
        let start_hidden: StartHidden =
            Arc::new(|_file, _args, _options| -> Box<dyn HiddenProcess> {
                panic!("startHidden must not be called")
            });
        PresetContext {
            emu_dir: self.dir.join("emu"),
            data_dir: self.dir.join("data"),
            log: Logger::silent(),
            first_time,
            previous_version: previous_version.or(if first_time { None } else { Some(3) }),
            run,
            start_hidden,
        }
    }

    pub async fn cleanup(&self) {
        let _ = tokio::fs::remove_dir_all(&self.dir).await;
    }
}

pub async fn preset_fixture(name: &str) -> PresetFixture {
    let tmp = tempfile::Builder::new()
        .prefix(&format!("playout-preset-{name}-"))
        .tempdir()
        .expect("a temp folder");
    PresetFixture {
        dir: tmp.path().to_path_buf(),
        run_calls: Arc::new(AtomicUsize::new(0)),
        _tmp: tmp,
    }
}
