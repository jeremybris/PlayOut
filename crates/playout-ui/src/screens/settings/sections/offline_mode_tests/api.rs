//! The API of the Offline Mode tests (`vi.mock('../../../api/client', ..)`): `peer_party_offline_status` and
//! `peer_party_offline_refresh` answer, `emit` sends an event, and anything else Settings › Library asks for (sources,
//! tabs, ...) never answers, as the original's proxy did. A Rust trait needs them all written out: a method PlayOutApi
//! gains goes here too.

#![allow(unused_imports, clippy::too_many_arguments)]

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::*;
use playout_shared::controller_wake::ControllerWakeStatus;
use playout_shared::convert::{
    ConvertDirectionRequest, ConvertMissing, ConvertNeed, ConvertRequest, ConvertStatus,
};
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveRequest,
    EmulationMoveResult,
};
use playout_shared::friends::SteamFriendsStatus;
use playout_shared::memory::MemoryStatus;
use playout_shared::metadata_cloud::{
    MetadataCloudConfigPatch, MetadataCloudStatus, MetadataSuggestion,
};
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField, MetadataLayers};
use playout_shared::overlay::{
    DisplayMode, DisplayStatus, HomeButtonStatus, MediaAction, MediaSession, MusicLibrary,
    OverlayState, PerformanceStatus, PowerChoice,
};
use playout_shared::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel,
};
use playout_shared::parked_notices::ParkedNotice;
use playout_shared::pc_saves::{PcSaveFolderCheck, PcSaveView};
use playout_shared::peerparty::{
    OfflineModeStatus, PeerPartyCompatible, PeerPartyInviteResult, PeerPartyOverlayStatus,
    PeerPartyPlayOptions, PeerPartySession, PeerPartyStatus,
};
use playout_shared::recomp::{
    GameFileState, GameRecomps, RecompAddInput, RecompBrowseView, RecompCatalogStatus,
    RecompCloudState, RecompDeleteChoice, RecompExecutables, RecompHeldAnswer, RecompHeldImage,
    RecompImageOffer, RecompImportRequest, RecompImportResult, RecompImportScan,
    RecompLaunchResult, RecompRelease, RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, AppInfo, CredentialCheck, CredentialService, DiscoveredHost,
    EmulatorSetupStatus, EmulatorStatus, GameDetails, GameUserPatch, IgdbLoginStatus,
    ImportOwnedResult, ImportResult, InstallProgress, InstallQueueEntry, InstallResult,
    LaunchResult, LibraryGame, LocalDeleteOptions, LocalDeletePlan, LocalDeleteResult,
    MetadataCandidate, PairedHost, ParkResumeState, PerfSample, PlayOutEvent, PlayOutEventName,
    PlaySession, PowerAction, PowerMode, Ps3UpdateResult, RetroAchievementsStatus, ScanResult,
    ScreenLibrarySnapshot, ScreenRemoteLibrary, ServiceCredentials, Settings, SettingsPatch,
    SourceId, SourceStatus, SteamDlcInfo, SteamDlcResult, SteamScreenshot, StorageDrive,
    StoreSourceId, StreamingStatus, SystemInfo, SystemStatus, UpdateStatus, WindowsSettingsPage,
};
use playout_shared::upgrades::{UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};

/// What the settings page asks: a status to answer with, and how often a refresh was asked for.
pub struct SpyApi {
    /// What `api.peerPartyOfflineStatus()` answers.
    pub status: Mutex<OfflineModeStatus>,
    /// How often `api.peerPartyOfflineRefresh()` was called.
    pub refreshed: Mutex<u32>,
    events: EventHub,
}

impl SpyApi {
    pub fn new(status: OfflineModeStatus) -> Self {
        Self {
            status: Mutex::new(status),
            refreshed: Mutex::new(0),
            events: EventHub::default(),
        }
    }

    /// `listeners.get(event)(payload)`.
    pub fn emit(&self, event: PlayOutEvent) {
        self.events.emit(&event);
    }
}

/// `new Promise(() => undefined)`.
async fn never<T>() -> ApiResult<T> {
    std::future::pending().await
}

#[async_trait]
impl PlayOutApi for SpyApi {
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        never().await
    }

    async fn get_game(&self, _id: &str) -> ApiResult<Option<LibraryGame>> {
        never().await
    }

    async fn get_game_details(&self, _id: &str) -> ApiResult<Option<GameDetails>> {
        never().await
    }

    async fn update_game(&self, _id: &str, _patch: GameUserPatch) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn get_metadata_layers(&self, _id: &str) -> ApiResult<MetadataLayers> {
        never().await
    }

    async fn set_metadata_edit(
        &self,
        _id: &str,
        _edit: MetadataEdit,
        _clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn clear_metadata_edit(
        &self,
        _id: &str,
        _fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        never().await
    }

    async fn set_metadata_cloud_config(
        &self,
        _patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        never().await
    }

    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        never().await
    }

    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        never().await
    }

    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        never().await
    }

    async fn resolve_metadata_suggestion(
        &self,
        _number: i64,
        _action: MetadataSuggestionAction,
        _head_sha: &str,
    ) -> ApiResult<()> {
        never().await
    }

    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        never().await
    }

    async fn remove_game(&self, _id: &str) -> ApiResult<()> {
        never().await
    }

    async fn get_local_delete_plan(&self, _id: &str) -> ApiResult<LocalDeletePlan> {
        never().await
    }

    async fn delete_game_locally(
        &self,
        _id: &str,
        _options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        never().await
    }

    async fn update_ps3_game(&self, _game_id: &str) -> ApiResult<Ps3UpdateResult> {
        never().await
    }

    async fn get_sessions(&self, _game_id: &str) -> ApiResult<Vec<PlaySession>> {
        never().await
    }

    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        never().await
    }

    async fn scan_sources(&self, _ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        never().await
    }

    async fn generate_folders(
        &self,
        _kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        never().await
    }

    async fn plan_emulation_move(
        &self,
        _request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        never().await
    }

    async fn start_emulation_move(
        &self,
        _to: &str,
        _mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        never().await
    }

    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        never().await
    }

    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        never().await
    }

    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        never().await
    }

    async fn add_manual_game(&self, _input: AddManualGameInput) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn add_games_from_folder(&self, _folder: &str) -> ApiResult<Vec<LibraryGame>> {
        never().await
    }

    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        never().await
    }

    async fn sign_in(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        never().await
    }

    async fn sign_out(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        never().await
    }

    async fn import_owned(
        &self,
        _sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        never().await
    }

    async fn install_game(&self, _id: &str) -> ApiResult<InstallResult> {
        never().await
    }

    async fn steam_dlc(&self, _game_id: &str) -> ApiResult<SteamDlcInfo> {
        never().await
    }

    async fn set_steam_dlc(&self, _game_id: &str, _disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        never().await
    }

    async fn open_steam_dlc_page(&self, _game_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn upgrade_status(&self, _game_id: &str) -> ApiResult<UpgradeStatus> {
        never().await
    }

    async fn run_upgrade(
        &self,
        _game_id: &str,
        _action: UpgradeAction,
    ) -> ApiResult<UpgradeStatus> {
        never().await
    }

    async fn cancel_upgrade(&self, _game_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        never().await
    }

    async fn cancel_install_tracking(&self, _id: &str) -> ApiResult<()> {
        never().await
    }

    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        never().await
    }

    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        never().await
    }

    async fn remove_from_install_queue(&self, _game_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn move_in_install_queue(&self, _game_id: &str, _delta: i32) -> ApiResult<()> {
        never().await
    }

    async fn pause_install(&self, _game_id: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn resume_install(&self, _game_id: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        never().await
    }

    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        never().await
    }

    async fn set_emulator_path(
        &self,
        _emulator_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        never().await
    }

    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        never().await
    }

    async fn setup_emulators(&self, _ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        never().await
    }

    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        never().await
    }

    async fn import_esde(&self) -> ApiResult<ImportResult> {
        never().await
    }

    async fn launch_game(
        &self,
        _id: &str,
        _options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        never().await
    }

    async fn set_launch_default(
        &self,
        _id: &str,
        _option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn find_launch_programs(&self, _id: &str) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        never().await
    }

    async fn refresh_metadata(
        &self,
        _ids: Option<&[String]>,
        _options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        never().await
    }

    async fn search_metadata(
        &self,
        _game_id: &str,
        _query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        never().await
    }

    async fn apply_metadata(
        &self,
        _game_id: &str,
        _candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn get_achievements(&self, _game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        never().await
    }

    async fn get_steam_screenshots(
        &self,
        _game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        never().await
    }

    async fn refresh_install_size(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        never().await
    }

    async fn refresh_live_players(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        never().await
    }

    async fn refresh_active_players(&self) -> ApiResult<()> {
        never().await
    }

    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        never().await
    }

    async fn stop_hltb_times(&self) -> ApiResult<()> {
        never().await
    }

    async fn set_custom_media(
        &self,
        _game_id: &str,
        _kind: CustomMediaKind,
        _file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        never().await
    }

    async fn get_settings(&self) -> ApiResult<Settings> {
        never().await
    }

    async fn update_settings(&self, _patch: SettingsPatch) -> ApiResult<Settings> {
        never().await
    }

    async fn test_credentials(
        &self,
        _service: CredentialService,
        _credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        never().await
    }

    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        never().await
    }

    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        never().await
    }

    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        never().await
    }

    async fn choose_folder(&self, _title: Option<&str>) -> ApiResult<Option<String>> {
        never().await
    }

    async fn choose_file(&self, _options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        never().await
    }

    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        never().await
    }

    async fn set_volume(&self, _level: f64) -> ApiResult<()> {
        never().await
    }

    async fn set_muted(&self, _muted: bool) -> ApiResult<()> {
        never().await
    }

    async fn set_brightness(&self, _percent: f64) -> ApiResult<()> {
        never().await
    }

    async fn set_power_mode(&self, _mode: PowerMode) -> ApiResult<()> {
        never().await
    }

    async fn power_action(&self, _action: PowerAction) -> ApiResult<()> {
        never().await
    }

    async fn open_windows_settings(&self, _page: WindowsSettingsPage) -> ApiResult<()> {
        never().await
    }

    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        never().await
    }

    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        never().await
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> ApiResult<()> {
        never().await
    }

    async fn is_fullscreen(&self) -> ApiResult<bool> {
        never().await
    }

    async fn open_external(&self, _url: &str) -> ApiResult<()> {
        never().await
    }

    async fn open_web_viewer(
        &self,
        _kind: SteamLinkKind,
        _app_id: i64,
    ) -> ApiResult<WebViewerState> {
        never().await
    }

    async fn close_web_viewer(&self) -> ApiResult<()> {
        never().await
    }

    async fn steam_workshop_check(&self, _game_id: &str) -> ApiResult<Option<bool>> {
        never().await
    }

    async fn web_viewer_action(&self, _action: WebViewerAction) -> ApiResult<()> {
        never().await
    }

    async fn scroll_web_viewer(&self, _delta_y: f64) -> ApiResult<()> {
        never().await
    }

    async fn set_web_viewer_bounds(&self, _bounds: WebViewerBounds) -> ApiResult<()> {
        never().await
    }

    async fn set_web_viewer_visible(&self, _visible: bool) -> ApiResult<()> {
        never().await
    }

    async fn open_path(&self, _path: &str) -> ApiResult<()> {
        never().await
    }

    async fn show_item_in_folder(&self, _path: &str) -> ApiResult<()> {
        never().await
    }

    async fn open_folders(
        &self,
        _paths: &[String],
        _options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        never().await
    }

    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        never().await
    }

    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        never().await
    }

    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        never().await
    }

    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        never().await
    }

    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        never().await
    }

    async fn peer_party_status(&self, _game_id: &str) -> ApiResult<PeerPartyStatus> {
        never().await
    }

    async fn play_with_peer_party(
        &self,
        _game_id: &str,
        _options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        never().await
    }

    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        never().await
    }

    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        never().await
    }

    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        Ok(self.status.lock().clone())
    }

    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        *self.refreshed.lock() += 1;
        Ok(OfflineModeStatus {
            error: None,
            installed: true,
            name: Some("PP".to_string()),
            ..self.status.lock().clone()
        })
    }

    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        never().await
    }

    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        never().await
    }

    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        never().await
    }

    async fn check_convert(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        never().await
    }

    async fn choose_convert_paths(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        never().await
    }

    async fn start_convert(&self, _request: ConvertRequest) -> ApiResult<ConvertStatus> {
        never().await
    }

    async fn stop_convert(&self) -> ApiResult<()> {
        never().await
    }

    async fn open_convert_place(&self, _need: ConvertNeed) -> ApiResult<()> {
        never().await
    }

    async fn get_game_recomps(&self, _game_id: &str) -> ApiResult<Option<GameRecomps>> {
        never().await
    }

    async fn set_preferred_recomp(&self, _game_id: &str, _recomp_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn install_recomp(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn update_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn set_recomp_version(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn update_all_recomps(&self) -> ApiResult<()> {
        never().await
    }

    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        never().await
    }

    async fn uninstall_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn launch_recomp(
        &self,
        _game_id: &str,
        _recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        never().await
    }

    async fn get_recomp_releases(&self, _recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        never().await
    }

    async fn get_recomp_readme(&self, _recomp_id: &str) -> ApiResult<String> {
        never().await
    }

    async fn pick_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        never().await
    }

    async fn set_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        never().await
    }

    async fn list_recomp_executables(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        never().await
    }

    async fn set_recomp_executable(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        never().await
    }

    async fn pick_recomp_executable(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        never().await
    }

    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        never().await
    }

    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        never().await
    }

    async fn set_recomp_favorite(&self, _recomp_id: &str, _favorite: bool) -> ApiResult<()> {
        never().await
    }

    async fn add_recomp_to_library(&self, _recomp_id: &str) -> ApiResult<String> {
        never().await
    }

    async fn check_recomp_repo(&self, _url: &str) -> ApiResult<RecompRepoCheck> {
        never().await
    }

    async fn add_recomp(&self, _input: RecompAddInput) -> ApiResult<AddRecompResult> {
        never().await
    }

    async fn remove_added_recomp(&self, _recomp_id: &str, _uninstall: bool) -> ApiResult<()> {
        never().await
    }

    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        never().await
    }

    async fn scan_recomp_import(
        &self,
        _paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        never().await
    }

    async fn import_recomps(
        &self,
        _items: &[RecompImportRequest],
    ) -> ApiResult<RecompImportResult> {
        never().await
    }

    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        never().await
    }

    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        never().await
    }

    async fn set_recomp_auto_update(&self, _recomp_id: &str, _on: bool) -> ApiResult<()> {
        never().await
    }

    async fn set_recomp_save_paths(
        &self,
        _recomp_id: &str,
        _paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        never().await
    }

    async fn add_recomp_save_folder(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        never().await
    }

    async fn get_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        never().await
    }

    async fn find_recomp_save_folders(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        never().await
    }

    async fn set_recomp_cloud(&self, _recomp_id: &str, _enabled: bool) -> ApiResult<()> {
        never().await
    }

    async fn sync_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompCloudState> {
        never().await
    }

    async fn resolve_recomp_conflict(
        &self,
        _recomp_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        never().await
    }

    async fn get_pc_saves(&self, _game_id: &str) -> ApiResult<Option<PcSaveView>> {
        never().await
    }

    async fn inspect_pc_save_folder(
        &self,
        _game_id: &str,
        _path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        never().await
    }

    async fn set_pc_save_folder(
        &self,
        _game_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<PcSaveView> {
        never().await
    }

    async fn sync_pc_saves(&self, _game_id: &str) -> ApiResult<PcSaveView> {
        never().await
    }

    async fn resolve_pc_save_conflict(
        &self,
        _game_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        never().await
    }

    async fn answer_pc_save_copy(&self, _game_id: &str, _use_: bool) -> ApiResult<PcSaveView> {
        never().await
    }

    async fn open_recomp_folder(
        &self,
        _recomp_id: &str,
        _which: RecompFolderKind,
    ) -> ApiResult<()> {
        never().await
    }

    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        never().await
    }

    async fn answer_recomp_image_offer(
        &self,
        _key: &str,
        _answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        never().await
    }

    async fn ask_recomp_image_delete(
        &self,
        _game_id: &str,
        _recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        never().await
    }

    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        never().await
    }

    async fn answer_recomp_held_image(
        &self,
        _hold_id: &str,
        _answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        never().await
    }

    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        never().await
    }

    async fn get_vr_mod_releases(&self, _mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        never().await
    }

    async fn get_vr_mod_readme(&self, _mod_id: &str) -> ApiResult<String> {
        never().await
    }

    async fn download_vr_mod(&self, _mod_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn update_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        never().await
    }

    async fn remove_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn open_vr_mod_folder(&self, _mod_id: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn remove_streaming_client(&self, _client_id: &str) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        never().await
    }

    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        never().await
    }

    async fn set_park_hold(&self, _hold: bool) -> ApiResult<()> {
        never().await
    }

    async fn set_park_resume_state(&self, _state: ParkResumeState) -> ApiResult<()> {
        never().await
    }

    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        never().await
    }

    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        never().await
    }

    async fn pair_streaming_host(&self, _address: &str, _pin: &str) -> ApiResult<PairedHost> {
        never().await
    }

    async fn remove_streaming_host(&self, _host_id: &str) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn set_streaming_host_address(
        &self,
        _host_id: &str,
        _address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        never().await
    }

    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        never().await
    }

    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        never().await
    }

    async fn stream_game(&self, _game_id: &str, _host_id: Option<&str>) -> ApiResult<()> {
        never().await
    }

    async fn stop_stream(&self) -> ApiResult<()> {
        never().await
    }

    async fn set_remote_favorite(&self, _game_id: &str, _favorite: bool) -> ApiResult<()> {
        never().await
    }

    async fn download_remote_rom(&self, _game_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn cancel_remote_rom_download(&self, _game_id: &str) -> ApiResult<()> {
        never().await
    }

    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        never().await
    }

    async fn start_combo_capture(&self) -> ApiResult<()> {
        never().await
    }

    async fn stop_combo_capture(&self) -> ApiResult<()> {
        never().await
    }

    async fn open_overlay(&self) -> ApiResult<()> {
        never().await
    }

    async fn close_overlay(&self) -> ApiResult<()> {
        never().await
    }

    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        never().await
    }

    async fn show_play_out(&self) -> ApiResult<()> {
        never().await
    }

    async fn quit_running_game(&self) -> ApiResult<bool> {
        never().await
    }

    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        never().await
    }

    async fn apply_power_profile(
        &self,
        _profile: ApplyPowerProfileChoice,
        _for_game: Option<Option<&str>>,
        _options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        never().await
    }

    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        never().await
    }

    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        never().await
    }

    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        never().await
    }

    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        never().await
    }

    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        never().await
    }

    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        never().await
    }

    async fn set_display_mode(&self, _mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        never().await
    }

    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        never().await
    }

    async fn set_frame_limit(&self, _fps: u32) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn set_frame_limit_sync(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn set_perf_overlay_level(
        &self,
        _level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn set_auto_hdr(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn set_cpu_boost(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        never().await
    }

    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        never().await
    }

    async fn set_endurance_gaming(&self, _value: &str) -> ApiResult<IntelGraphicsStatus> {
        never().await
    }

    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        never().await
    }

    async fn media_control(&self, _action: MediaAction) -> ApiResult<Option<MediaSession>> {
        never().await
    }

    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        never().await
    }

    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        never().await
    }

    async fn get_steam_friends(
        &self,
        _options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        never().await
    }

    async fn message_steam_friend(&self, _steam_id: &str) -> ApiResult<()> {
        never().await
    }

    fn on(&self, listener: EventListener) -> Unsubscribe {
        self.events.subscribe(listener)
    }
}
