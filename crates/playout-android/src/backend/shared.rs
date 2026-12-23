// What the Android backend uses of PlayOut's shared services (no TypeScript counterpart).
//
// PORT-NOTE: in TypeScript the Android backend imported the main-process modules directly (`../../../src/main/...`):
// the stores, the library service, the scan service, the ROM scanner, the scrapers, the shared IPC handlers. Their
// Rust port is `playout-core`. What this backend needs of it is named as the traits below, each one the face of one
// playout-core type with that type's method names and arguments: core_backend.rs implements them on those types (and
// `SharedBackend`, the part of `start()` in backend/mod.rs (index.ts) that constructed the services), and the unit
// tests of the Android services run on in-memory stand-ins (test_support.rs).
//
// | here               | playout-core                                                   |
// | ------------------ | -------------------------------------------------------------- |
// | `SettingsAccess`   | `store::settings_store::SettingsStore`                          |
// | `LibraryAccess`    | `services::library_service::LibraryService`                     |
// | `Events`           | `events::EventBus`                                              |
// | `ImageCache`       | `scrapers::image_cache::ImageCache`                             |
// | `SharedEmulation`  | `emulation::systems` (catalog), `rom_scanner`, `esde_import`    |
// | `ScanAccess`       | `services::scan_service::ScanService`                           |
// | `RatingsAccess`    | `scrapers::review_scores::ReviewScoresService`                  |
// | `ScanContext`, `ManualGameInput`                | `providers::types`                 |
// | `ActiveSession`                                 | `services::library_service`        |
// | `EsdeImportUpdate`, `ResolvedLaunch`, `LaunchResolution` | `emulation::types`        |

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use playout_shared::api::{AddManualGameInput, EventListener, PlayOutApi};
use playout_shared::types::{
    Game, GameMetadata, GameUserPatch, LaunchError, MediaKind, Platform, PlayOutEvent, ScanResult,
    ScannedGame, Settings, SettingsPatch, SourceId, SystemDefinition,
};
use serde::{Deserialize, Serialize};

use super::apps::AndroidAppsProvider;
use super::emulation::AndroidEmulationService;
use super::launcher::AndroidLauncher;
use super::native::Unsubscribe;
use super::system::AndroidSystem;
use super::unsupported::UnsupportedServices;
use super::AndroidWindow;

/// The settings store (settings.json).
pub trait SettingsAccess: Send + Sync {
    fn get(&self) -> Settings;
    /// Lay a patch over the settings and save.
    fn update(&self, patch: SettingsPatch) -> Settings;
    /// Change the settings in place and save.
    fn mutate(&self, mutator: &mut dyn FnMut(&mut Settings)) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

/// A session the launcher has open (`LibraryService.beginSession`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ActiveSession {
    pub session_id: String,
    pub game_id: String,
    pub started_at: String,
}

/// The library service.
pub trait LibraryAccess: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// The game, or the error "Unknown game <id>".
    fn require_game(&self, id: &str) -> anyhow::Result<Game>;
    /// The game as shown (cloud and the user's own edits laid over).
    fn get_game_view(&self, id: &str) -> Option<Game>;
    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<Game>;
    fn remove_game(&self, id: &str);
    /// Set (or, with `None`, remove) one of the game's media URLs.
    fn set_media(&self, id: &str, kind: MediaKind, url: Option<&str>) -> Option<Game>;
    fn register_platforms(&self, platforms: &[Platform]);
    /// Start a play session now: last played, play count, 'session:started'.
    fn begin_session(&self, game_id: &str) -> ActiveSession;
    /// End a session. `minutes`: the measured play time; without it the wall-clock difference is used.
    fn end_session(&self, active: &ActiveSession, minutes: Option<i64>);
}

/// The event bus of the services.
pub trait Events: Send + Sync {
    fn emit(&self, event: PlayOutEvent);
    /// Listen to every event the services emit.
    fn on_any(&self, listener: EventListener) -> Unsubscribe;
}

/// The media cache (the one method the Android backend calls itself).
#[async_trait]
pub trait ImageCache: Send + Sync {
    /// Download a remote image into the cache; the media:// URL, or `None` when there is no such image.
    async fn import_remote(
        &self,
        game_id: &str,
        kind: MediaKind,
        url: &str,
    ) -> anyhow::Result<Option<String>>;
}

/// What a provider is given for a scan (`providers/types.ts` ScanContext; its `log` is `tracing` here).
#[derive(Clone)]
pub struct ScanContext {
    pub settings: Settings,
    /// Directory holding the bundled data files (resources/systems).
    pub resources_dir: String,
    /// Report progress while scanning (count so far, optional message).
    pub progress: Arc<dyn Fn(i64, Option<&str>) + Send + Sync>,
}

/// `providers/types.ts` ManualGameInput: the same record as the API's.
pub type ManualGameInput = AddManualGameInput;

/// What the ROM scanner found under the ROM root.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RomScan {
    pub games: Vec<ScannedGame>,
    pub unknown_folders: Vec<String>,
}

/// One game's ES-DE gamelist entry and media (`emulation/types.ts` EsdeImportUpdate).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeImportUpdate {
    pub game_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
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

/// The result of `EmulationService.importEsde`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EsdeImport {
    pub updates: Vec<EsdeImportUpdate>,
    pub esde_home: Option<String>,
    /// System id -> EmulatorCommand id of each gamelist's system-wide <alternativeEmulator> label.
    pub preferred_emulators: IndexMap<String, String>,
}

/// A command line to start (`emulation/types.ts` ResolvedLaunch). Android never makes one: it starts intents.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLaunch {
    pub file: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub run_in_background: bool,
    pub hide_window: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emulator_id: Option<String>,
}

/// `emulation/types.ts` LaunchResolution: `{ ok: true, ... } | { ok: false, error }`.
#[derive(Debug, Clone, PartialEq)]
pub enum LaunchResolution {
    Resolved(ResolvedLaunch),
    Failed { error: LaunchError },
}

/// The parts of main/emulation Android shares with Windows: the system catalog (built from Android's systems.json),
/// the ROM scanner and the ES-DE importer.
#[async_trait]
pub trait SharedEmulation: Send + Sync {
    /// All system definitions of the catalog.
    fn systems(&self) -> Vec<SystemDefinition>;
    fn find_system(&self, id: &str) -> Option<SystemDefinition>;
    /// Match a ROM-root subfolder name to a system (id or alias, case-insensitive).
    fn find_system_for_folder(&self, folder_name: &str) -> Option<SystemDefinition>;
    /// Platform rows for the given system ids (kind 'system', manufacturer icon).
    fn platforms_for_systems(&self, system_ids: &[String]) -> Vec<Platform>;
    /// `scanRomRoot({ romsRoot, findSystemForFolder, log, progress, arcadeAssets })` with this catalog and the MAME
    /// assets of the resources folder.
    async fn scan_rom_root(&self, roms_root: &str, ctx: &ScanContext) -> anyhow::Result<RomScan>;
    /// `importFromEsde({ games, systems, esdeHome, romsRoot, log })` with this catalog's systems.
    async fn import_from_esde(
        &self,
        games: &[Game],
        esde_home: Option<&str>,
        roms_root: Option<&str>,
    ) -> anyhow::Result<EsdeImport>;
}

/// The scan service.
#[async_trait]
pub trait ScanAccess: Send + Sync {
    /// Scan the given sources (all of them without `ids`) and merge the result into the library.
    async fn run(&self, ids: Option<&[SourceId]>) -> anyhow::Result<ScanResult>;
    /// Called after a scan with the source and the ids of the games it added.
    fn on_new_games(&self, listener: Arc<dyn Fn(SourceId, &[String]) + Send + Sync>)
        -> Unsubscribe;
}

/// The review scores' background pass.
pub trait RatingsAccess: Send + Sync {
    /// Look for the scores still missing.
    fn kick(&self);
    /// Let go of what can be read again (Game Mag Ratings' index).
    fn trim(&self);
}

/// Where every event of the services also goes: to the UI's listeners (`emit(message.event, message.payload)`).
pub type EmitEvent = Arc<dyn Fn(&PlayOutEvent) + Send + Sync>;

/// The events, the library and the media cache, once the stores are open (`start_library`).
#[derive(Clone)]
pub struct SharedLibrary {
    pub events: Arc<dyn Events>,
    pub library: Arc<dyn LibraryAccess>,
    pub image_cache: Arc<dyn ImageCache>,
}

/// The Android half of the handlers' `AppServices`: what index.ts put into `services` beside the shared ones.
#[derive(Clone)]
pub struct AndroidServices {
    /// The Windows-only services, answering "not here" (`...unsupportedServices(...)`).
    pub unsupported: Arc<UnsupportedServices>,
    pub emulation: Arc<AndroidEmulationService>,
    /// `providers.manual`, and the first of `providers.all()`.
    pub apps: Arc<AndroidAppsProvider>,
    pub launcher: Arc<AndroidLauncher>,
    pub system: Arc<AndroidSystem>,
    pub window: Arc<AndroidWindow>,
    pub exit_app: Arc<dyn Fn() + Send + Sync>,
    pub show_touch_keyboard: Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>,
}

/// The shared services that exist once the handlers are made (`finish`).
#[derive(Clone)]
pub struct SharedHandlers {
    /// `createHandlers(services)`: the shared IPC handlers, as the API they implement.
    pub handlers: Arc<dyn PlayOutApi>,
    pub scan: Arc<dyn ScanAccess>,
    pub ratings: Arc<dyn RatingsAccess>,
}

/// The shared services of `start()` (backend/mod.rs), in the order index.ts made them. `CoreShared`
/// (core_backend.rs) implements it with playout-core; the unit tests with in-memory stand-ins.
#[async_trait]
pub trait SharedBackend: Send + Sync {
    /// The settings, library and sessions stores of `<user_data>/settings.json`, `library.json` and
    /// `sessions.json`, loaded.
    async fn open_stores(&self, user_data: &str) -> anyhow::Result<Arc<dyn SettingsAccess>>;
    /// `setMainLanguage(language)`: the language of the messages the services write.
    fn set_main_language(&self, language: &str);
    /// The event bus (every event also goes to `emit`), the library service with its cloud overlay, the metadata
    /// cloud and the game database (both started in the background, a failure logged) and the image cache of
    /// `<user_data>/media`.
    async fn start_library(
        &self,
        user_data: &str,
        app_version: &str,
        emit: EmitEvent,
    ) -> anyhow::Result<SharedLibrary>;
    /// `parseSystemCatalog(systems_text, source)` and `loadMameAssets(resources_dir + '/mame-assets.json')`.
    fn emulation(
        &self,
        systems_text: &str,
        source: &str,
        resources_dir: &str,
    ) -> anyhow::Result<Arc<dyn SharedEmulation>>;
    /// The rest: the ROM provider and the provider registry (`[apps, rom]`), the metadata service, the review
    /// scores (`ratings:progress` events; state in `<user_data>/review-scores.json`, Game Mag Ratings' cache in
    /// `<user_data>/gmr-cache`), the scan service, and the shared handlers over all of them and `services`.
    async fn finish(&self, services: AndroidServices) -> anyhow::Result<SharedHandlers>;
    /// `settings.tryFlush()`, `libraryStore.tryFlush()` and `sessionsStore.tryFlush()`: write what is pending.
    async fn flush_stores(&self);
}
