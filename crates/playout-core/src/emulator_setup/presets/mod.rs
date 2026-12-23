// <generated-mods> (keep this block; module list is generated)
pub mod azahar;
pub mod big_picture;
pub mod dolphin;
pub mod duckstation;
pub mod flycast;
pub mod keys;
pub mod mame;
pub mod melonds;
pub mod mgba;
pub mod model2;
pub mod pad_bindings;
pub mod pcsx2;
pub mod ppsspp;
pub mod retroarch;
pub mod rpcs3;
pub mod ryujinx;
pub mod scummvm;
pub mod sdl_pads;
pub mod test_helpers;
pub mod types;
#[cfg(test)]
mod azahar_tests;
#[cfg(test)]
mod dolphin_tests;
#[cfg(test)]
mod duckstation_tests;
#[cfg(test)]
mod flycast_tests;
#[cfg(test)]
mod mame_tests;
#[cfg(test)]
mod melonds_tests;
#[cfg(test)]
mod mgba_tests;
#[cfg(test)]
mod model2_tests;
#[cfg(test)]
mod pcsx2_tests;
#[cfg(test)]
mod ppsspp_tests;
#[cfg(test)]
mod retroarch_tests;
#[cfg(test)]
mod rpcs3_tests;
#[cfg(test)]
mod ryujinx_tests;
#[cfg(test)]
mod scummvm_tests;
// </generated-mods>
use std::sync::LazyLock;

use futures::future::BoxFuture;
use indexmap::IndexMap;

pub use types::{ApplyPresets, PresetContext, PresetDeferredError};

/// One emulator module's `apply_presets` as an [`ApplyPresets`].
macro_rules! preset {
    ($module:ident) => {{
        fn apply(ctx: &PresetContext) -> BoxFuture<'_, anyhow::Result<()>> {
            Box::pin($module::apply_presets(ctx))
        }
        apply as ApplyPresets
    }};
}

/// The fullscreen and controller presets per find-rules id (docs/emulator-setup.md, "Fullscreen and controllers").
/// The service runs them once per emulator and records PRESETS_VERSION in the manifest.
pub static PRESETS: LazyLock<IndexMap<&'static str, ApplyPresets>> = LazyLock::new(|| {
    IndexMap::from([
        ("DUCKSTATION", preset!(duckstation)),
        ("PCSX2", preset!(pcsx2)),
        ("RPCS3", preset!(rpcs3)),
        ("DOLPHIN", preset!(dolphin)),
        ("PPSSPP", preset!(ppsspp)),
        ("FLYCAST", preset!(flycast)),
        ("AZAHAR", preset!(azahar)),
        ("MELONDS", preset!(melonds)),
        ("MGBA", preset!(mgba)),
        ("RYUJINX", preset!(ryujinx)),
        ("M2EMULATOR", preset!(model2)),
        ("SCUMMVM", preset!(scummvm)),
        ("MAME", preset!(mame)),
        ("RETROARCH", preset!(retroarch)),
    ])
});

/// 1: fullscreen and controllers (0.1.84). 2: Big Picture and the Start + Select menu (big_picture.rs). 3: the
/// user's PCSX2 settings (pcsx2.rs PCSX2_SETTINGS).
///
/// Bump when a preset changes in a way existing installs should get: the service runs the presets again (with
/// first_time false) for every emulator whose recorded version is older.
pub const PRESETS_VERSION: u32 = 3;

/// What this folder's tests build their contexts and fixtures with (one place for the shapes of `types.rs` and
/// `test_helpers.rs`).
#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use futures::FutureExt;

    use super::test_helpers::{preset_fixture, PresetFixture};
    use super::types::HiddenProcess;
    use super::PresetContext;
    use crate::logger::Logger;

    /// The context the azahar, dolphin and melonDS tests build by hand: a runner and a start_hidden that are never
    /// used ("not used"), `previous_version` none for a first-time run, else 3.
    pub(crate) fn context(emu_dir: &Path, data_dir: &Path, first_time: bool) -> PresetContext {
        PresetContext {
            emu_dir: emu_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            run: Arc::new(|_file, _args, _options| {
                async { Err(anyhow::anyhow!("not used")) }.boxed()
            }),
            log: Logger::silent(),
            first_time,
            previous_version: if first_time { None } else { Some(3) },
            start_hidden: Arc::new(|_file, _args, _options| -> Box<dyn HiddenProcess> {
                panic!("not used")
            }),
        }
    }

    /// `presetFixture(name)` of test-helpers.ts as the tests here use it.
    pub(crate) struct Fx(PresetFixture);

    impl Fx {
        pub(crate) async fn new(name: &str) -> Fx {
            Fx(preset_fixture(name).await)
        }

        pub(crate) fn dir(&self) -> PathBuf {
            PathBuf::from(&self.0.dir)
        }

        /// `fx.ctx(firstTime)`.
        pub(crate) fn ctx(&self, first_time: bool) -> PresetContext {
            self.0.ctx(first_time, None)
        }

        /// `fx.ctx(firstTime, previousVersion)`.
        pub(crate) fn ctx_from(&self, first_time: bool, previous_version: u32) -> PresetContext {
            self.0.ctx(first_time, Some(previous_version))
        }

        /// How often a context's runner was called (`expect(fx.ctx(true).run).not.toHaveBeenCalled()`).
        pub(crate) fn run_calls(&self) -> usize {
            self.0.run_calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        pub(crate) async fn cleanup(self) {
            self.0.cleanup().await;
        }
    }
}
