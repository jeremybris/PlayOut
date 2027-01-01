//! The provider contract (port of `src/main/providers/types.ts`): what a source of installed games answers, and what
//! a scan hands it.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::types::{
    ClientInfo, Game, LaunchOption, Platform, ScannedGame, Settings, SourceId,
};

use crate::logger::Logger;

/// `ScanContext.progress`: (count so far, optional message).
pub type ScanProgress = Arc<dyn Fn(usize, Option<&str>) + Send + Sync>;

#[derive(Clone)]
pub struct ScanContext {
    pub settings: Settings,
    pub log: Logger,
    /// Directory holding the bundled data files (resources/systems).
    pub resources_dir: PathBuf,
    /// Report progress while scanning (count so far, optional message).
    pub progress: ScanProgress,
}

impl ScanContext {
    /// Report progress while scanning (count so far, optional message).
    pub fn progress(&self, found: usize, message: Option<&str>) {
        (self.progress)(found, message)
    }
}

impl fmt::Debug for ScanContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScanContext")
            .field("log", &self.log)
            .field("resources_dir", &self.resources_dir)
            .finish_non_exhaustive()
    }
}

/// A source of installed games. Providers are stateless with respect to the library: they only return what is
/// installed right now; `LibraryService.mergeScan` reconciles that with the stored games.
#[async_trait]
pub trait GameProvider: Send + Sync {
    fn id(&self) -> SourceId;
    fn name(&self) -> String;
    /// Platform rows this provider populates (store providers: one; rom: the systems seen in the last scan; manual:
    /// PC).
    fn platforms(&self) -> Vec<Platform>;
    /// Whether the store client is installed (and where). Manual/rom providers always report installed: true.
    async fn detect_client(&self) -> anyhow::Result<ClientInfo>;
    /// True when games can exist without the client (GOG offline installers): the scan runs even when
    /// detect_client() reports installed: false.
    fn scans_without_client(&self) -> bool {
        false
    }
    async fn scan_installed(&self, ctx: &ScanContext) -> anyhow::Result<Vec<ScannedGame>>;
    /// Folders the last `scan_installed` should have looked into and could not reach (a Steam library on an
    /// unplugged drive). The scan says nothing about the games installed under them: the scan service keeps those
    /// as they are instead of marking them not installed.
    ///
    /// PORT-NOTE: an optional method in TS (`provider.unreachableRoots?.() ?? []`); the default here is that empty
    /// list.
    fn unreachable_roots(&self) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ManualGameInput {
    pub exe_path: String,
    pub title: Option<String>,
    pub args: Option<String>,
    pub cwd: Option<String>,
}

#[async_trait]
pub trait ManualProvider: GameProvider {
    /// Build the ScannedGame for a user-chosen executable (does not touch the library).
    async fn add_game(&self, input: ManualGameInput) -> anyhow::Result<ScannedGame>;
    /// Find executables that look like games under a folder (Playnite-style heuristics).
    async fn scan_folder(&self, folder: &str) -> anyhow::Result<Vec<ScannedGame>>;
    /// A game's other programs in its install folder, as suggested launch options (refuses too-broad folders).
    ///
    /// PORT-NOTE: TS takes `Pick<Game, 'installDir' | 'exePath' | 'launch'>`; only those three fields are read.
    async fn find_programs(&self, game: &Game) -> anyhow::Result<Vec<LaunchOption>>;
}

pub trait RomProvider: GameProvider {
    /// ROM-root subfolders that matched no known system in the last scan.
    fn last_unknown_folders(&self) -> Vec<String>;
    /// The last scan could not list the games installed in RPCS3's hard drive: they are not missing.
    fn ps3_games_unlisted(&self) -> bool {
        false
    }
}

/// Every provider of the app, and the two that have more than the common contract.
#[derive(Clone)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn GameProvider>>,
    pub manual: Arc<dyn ManualProvider>,
    pub rom: Arc<dyn RomProvider>,
}

impl ProviderRegistry {
    /// `providers` is what `all()` answers, in that order (the manual and rom providers included, as in TS).
    pub fn new(
        providers: Vec<Arc<dyn GameProvider>>,
        manual: Arc<dyn ManualProvider>,
        rom: Arc<dyn RomProvider>,
    ) -> Self {
        ProviderRegistry {
            providers,
            manual,
            rom,
        }
    }

    pub fn all(&self) -> Vec<Arc<dyn GameProvider>> {
        self.providers.clone()
    }

    /// The provider of a source. As with the TS `Map` built from the list, the last one of an id wins.
    pub fn get(&self, id: SourceId) -> Option<Arc<dyn GameProvider>> {
        self.providers.iter().rev().find(|p| p.id() == id).cloned()
    }
}

impl fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ids: Vec<&'static str> = self.providers.iter().map(|p| p.id().as_str()).collect();
        f.debug_struct("ProviderRegistry")
            .field("providers", &ids)
            .finish_non_exhaustive()
    }
}
