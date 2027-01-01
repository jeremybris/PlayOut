use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{
    EmulatorStatus, Game, GameMetadata, LaunchError, MediaKind, Platform, ScannedGame,
    SystemDefinition, SystemInfo,
};
use serde::{Deserialize, Serialize};

use crate::logger::Logger;
use crate::providers::types::ScanContext;
use crate::store::settings_store::SettingsStore;

/// A launch command ready to spawn (the TS `{ ok: true, ... }` arm of `LaunchResolution`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLaunch {
    pub file: String,
    /// Argv for the launcher (each entry is one argument). For %ESCAPESPECIALS% commands (`cmd.exe /C %ROM%`) the
    /// ROM argument is already caret-escaped for cmd.exe, as ES-DE does; it still needs no other quoting.
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// %RUNINBACKGROUND%: do not minimize PlayOut / do not wait for a window.
    pub run_in_background: bool,
    /// %HIDEWINDOW%: spawn with windowsHide.
    pub hide_window: bool,
    /// The find-rules id of the emulator started (%EMULATOR_X%), when the command names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
}

/// PORT-NOTE: the TS union `ResolvedLaunch | { ok: false; error: LaunchError }` is told apart by its boolean `ok`;
/// here it is a `Result` (`Ok(resolved)` / `Err(error)`), which says the same and needs no flag. It never leaves
/// the main process, so no wire shape depends on it.
pub type LaunchResolution = Result<ResolvedLaunch, LaunchError>;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeImportUpdate {
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Only the fields the gamelist entry carries (TS `Partial<GameMetadata>`).
    pub metadata: GameMetadata,
    /// Absolute paths of ES-DE media files to copy into the cache (never keyed 'screenshot').
    pub local_media: IndexMap<MediaKind, String>,
    /// Play state from the gamelist entry (only set when the entry carries it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorite: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playtime_minutes: Option<i64>,
    /// ISO 8601 timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<String>,
    /// EmulatorCommand id matching the entry's <altemulator> label, when the system has such a command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
}

/// What `EmulationService::scan_roms` answers (inline in TS).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanRomsResult {
    pub games: Vec<ScannedGame>,
    pub unknown_folders: Vec<String>,
    /// The games installed in RPCS3's hard drive could not be listed: none of them is in `games`, none of them is gone.
    pub ps3_games_unlisted: bool,
}

/// What `EmulationService::import_esde` answers (inline in TS).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportEsdeResult {
    pub updates: Vec<EsdeImportUpdate>,
    pub esde_home: Option<String>,
    /// System id -> EmulatorCommand id.
    pub preferred_emulators: IndexMap<String, String>,
}

#[async_trait]
pub trait EmulationService: Send + Sync {
    /// All system definitions from resources/systems/systems.json.
    fn systems(&self) -> Vec<SystemDefinition>;
    fn find_system(&self, id: &str) -> Option<SystemDefinition>;
    /// Match a ROM-root subfolder name to a system (id or alias, case-insensitive).
    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition>;
    /// Systems with game counts and resolved emulators, for the Settings UI.
    async fn system_infos(
        &self,
        game_counts: &IndexMap<String, i64>,
    ) -> anyhow::Result<Vec<SystemInfo>>;
    /// Platform rows for the given system ids (kind 'system', manufacturer icon).
    fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform>;
    /// Resolve every emulator referenced by the systems through find-rules and user overrides.
    async fn emulators(&self) -> anyhow::Result<Vec<EmulatorStatus>>;
    /// Walk the ROM root and return one ScannedGame per ROM plus the subfolders that matched no system.
    async fn scan_roms(&self, ctx: &ScanContext) -> anyhow::Result<ScanRomsResult>;
    /// Expand the system's command template for this game into a spawnable command.
    async fn resolve_launch(&self, game: &Game, emulator_id: Option<&str>) -> LaunchResolution;
    /// Read an existing ES-DE installation's gamelists and downloaded media for the given ROM games.
    /// `preferred_emulators` maps system id -> EmulatorCommand id for each gamelist's system-wide
    /// <alternativeEmulator> label; the caller applies it to settings.emulators.preferred where the user has not
    /// chosen a command.
    async fn import_esde(&self, games: &[Game]) -> anyhow::Result<ImportEsdeResult>;
}

#[derive(Clone)]
pub struct EmulationDeps {
    pub settings: Arc<SettingsStore>,
    pub resources_dir: PathBuf,
    pub log: Logger,
}
