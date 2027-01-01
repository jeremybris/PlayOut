use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{ClientInfo, Platform, ScannedGame, SourceId};

use crate::emulation::types::EmulationService;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::fs::is_directory;

use super::types::{GameProvider, RomProvider, ScanContext};

/// What [`create_rom_provider`] is given (inline in TS: `deps: { emulation; log }`).
#[derive(Clone)]
pub struct RomProviderDeps {
    pub emulation: Arc<dyn EmulationService>,
    pub log: Logger,
}

/// The name PORTING.md's rule gives an inline options object; the same record as [`RomProviderDeps`].
pub type CreateRomProviderOptions = RomProviderDeps;

/// What the last scan left behind (the TS closure's `unknownFolders` and `platforms`).
#[derive(Default)]
struct LastScan {
    unknown_folders: Vec<String>,
    ps3_games_unlisted: bool,
    platforms: Vec<Platform>,
}

/// Thin provider over the emulation service's ROM scanner (what TS `createRomProvider` returned: a `RomProvider`).
///
/// PORT-NOTE: every method is an inherent one, and the `GameProvider` / `RomProvider` impls below only forward to
/// them, so callers holding the concrete type need no trait in scope.
pub struct RomGameProvider {
    emulation: Arc<dyn EmulationService>,
    // Kept as the TS kept it (the provider logs nothing itself).
    #[allow(dead_code)]
    log: Logger,
    last: Mutex<LastScan>,
}

/// Thin provider over the emulation service's ROM scanner.
pub fn create_rom_provider(deps: RomProviderDeps) -> RomGameProvider {
    RomGameProvider {
        emulation: deps.emulation,
        log: deps.log,
        last: Mutex::new(LastScan::default()),
    }
}

impl RomGameProvider {
    pub fn id(&self) -> SourceId {
        SourceId::Rom
    }

    pub fn name(&self) -> String {
        "ROMs".to_string()
    }

    pub fn platforms(&self) -> Vec<Platform> {
        self.last.lock().platforms.clone()
    }

    pub async fn detect_client(&self) -> ClientInfo {
        ClientInfo {
            installed: true,
            ..Default::default()
        }
    }

    pub async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        let Some(roms_root) = ctx
            .settings
            .library
            .roms_root
            .as_deref()
            .filter(|root| !root.is_empty())
        else {
            *self.last.lock() = LastScan::default();
            return Ok(Vec::new());
        };
        // A ROM folder that is not there (a drive not yet connected, a network share offline) fails the scan rather
        // than reporting no games: an empty result would take every ROM out of the library.
        if !is_directory(roms_root).await {
            anyhow::bail!(t_main(
                "mainApp.scan.romFolderMissing",
                Some(&translate_vars! { "folder" => roms_root }),
            ));
        }
        let result = self.emulation.scan_roms(ctx).await?;
        let system_ids: Vec<String> = result
            .games
            .iter()
            .map(|g| g.platform_id.clone())
            .collect::<IndexSet<String>>()
            .into_iter()
            .collect();
        // The unknown folders are kept before the platforms are asked for, as in TS (a failure there leaves them).
        {
            let mut last = self.last.lock();
            last.unknown_folders = result.unknown_folders;
            last.ps3_games_unlisted = result.ps3_games_unlisted;
        }
        let platforms = self.emulation.platforms_for_systems(&system_ids);
        self.last.lock().platforms = platforms;
        Ok(result.games)
    }

    /// ROM-root subfolders that matched no known system in the last scan.
    pub fn last_unknown_folders(&self) -> Vec<String> {
        self.last.lock().unknown_folders.clone()
    }
}

#[async_trait]
impl GameProvider for RomGameProvider {
    fn id(&self) -> SourceId {
        RomGameProvider::id(self)
    }

    fn name(&self) -> String {
        RomGameProvider::name(self)
    }

    fn platforms(&self) -> Vec<Platform> {
        RomGameProvider::platforms(self)
    }

    async fn detect_client(&self) -> anyhow::Result<ClientInfo> {
        Ok(RomGameProvider::detect_client(self).await)
    }

    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>> {
        RomGameProvider::scan_installed(self, ctx).await
    }
}

impl RomProvider for RomGameProvider {
    fn last_unknown_folders(&self) -> Vec<String> {
        RomGameProvider::last_unknown_folders(self)
    }

    fn ps3_games_unlisted(&self) -> bool {
        self.last.lock().ps3_games_unlisted
    }
}
