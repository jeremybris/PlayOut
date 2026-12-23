//! The API of the ConvertToggles and IgdbRejected tests (`vi.mock('../../../api/client', ..)`): the few methods the
//! originals answered, and every other one never answers (their `new Promise(() => undefined)`). A Rust trait needs
//! them all written out: a method PlayOutApi gains goes here too.

#![allow(unused_imports, clippy::too_many_arguments)]

use std::future::pending;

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
    AccountStatus, AchievementsInfo, AppInfo, CredentialCheck, CredentialCheckStatus,
    CredentialService, DiscoveredHost, EmulatorSetupStatus, EmulatorStatus, GameDetails,
    GameUserPatch, IgdbLoginStatus, ImportOwnedResult, ImportResult, InstallProgress,
    InstallQueueEntry, InstallResult, LaunchResult, LibraryGame, LocalDeleteOptions,
    LocalDeletePlan, LocalDeleteResult, MetadataCandidate, PairedHost, ParkResumeState, PerfSample,
    PlayOutEvent, PlayOutEventName, PlaySession, PowerAction, PowerMode, Ps3UpdateResult,
    RetroAchievementsStatus, ScanResult, ScreenLibrarySnapshot, ScreenRemoteLibrary,
    ServiceCredentials, Settings, SettingsPatch, SourceId, SourceStatus, SteamDlcInfo,
    SteamDlcResult, SteamScreenshot, StorageDrive, StoreSourceId, StreamingStatus, SystemInfo,
    SystemStatus, UpdateStatus, WindowsSettingsPage,
};
use playout_shared::upgrades::{UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};

#[derive(Default)]
pub struct SpyApi {
    /// `testCredentials.mock.calls`.
    pub credentials_tested: Mutex<Vec<(CredentialService, ServiceCredentials)>>,
    events: EventHub,
}

#[async_trait]
impl PlayOutApi for SpyApi {
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        pending().await
    }

    async fn get_game(&self, _id: &str) -> ApiResult<Option<LibraryGame>> {
        pending().await
    }

    async fn get_game_details(&self, _id: &str) -> ApiResult<Option<GameDetails>> {
        pending().await
    }

    async fn update_game(&self, _id: &str, _patch: GameUserPatch) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn get_metadata_layers(&self, _id: &str) -> ApiResult<MetadataLayers> {
        pending().await
    }

    async fn set_metadata_edit(
        &self,
        _id: &str,
        _edit: MetadataEdit,
        _clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn clear_metadata_edit(
        &self,
        _id: &str,
        _fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        pending().await
    }

    async fn set_metadata_cloud_config(
        &self,
        _patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        pending().await
    }

    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        pending().await
    }

    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        pending().await
    }

    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        pending().await
    }

    async fn resolve_metadata_suggestion(
        &self,
        _number: i64,
        _action: MetadataSuggestionAction,
        _head_sha: &str,
    ) -> ApiResult<()> {
        pending().await
    }

    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        pending().await
    }

    async fn remove_game(&self, _id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn get_local_delete_plan(&self, _id: &str) -> ApiResult<LocalDeletePlan> {
        pending().await
    }

    async fn delete_game_locally(
        &self,
        _id: &str,
        _options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        pending().await
    }

    async fn update_ps3_game(&self, _game_id: &str) -> ApiResult<Ps3UpdateResult> {
        pending().await
    }

    async fn get_sessions(&self, _game_id: &str) -> ApiResult<Vec<PlaySession>> {
        pending().await
    }

    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        pending().await
    }

    async fn scan_sources(&self, _ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        pending().await
    }

    async fn generate_folders(
        &self,
        _kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        pending().await
    }

    async fn plan_emulation_move(
        &self,
        _request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        pending().await
    }

    async fn start_emulation_move(
        &self,
        _to: &str,
        _mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        pending().await
    }

    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        pending().await
    }

    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        pending().await
    }

    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        pending().await
    }

    async fn add_manual_game(&self, _input: AddManualGameInput) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn add_games_from_folder(&self, _folder: &str) -> ApiResult<Vec<LibraryGame>> {
        pending().await
    }

    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        pending().await
    }

    async fn sign_in(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        pending().await
    }

    async fn sign_out(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        pending().await
    }

    async fn import_owned(
        &self,
        _sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        pending().await
    }

    async fn install_game(&self, _id: &str) -> ApiResult<InstallResult> {
        pending().await
    }

    async fn steam_dlc(&self, _game_id: &str) -> ApiResult<SteamDlcInfo> {
        pending().await
    }

    async fn set_steam_dlc(&self, _game_id: &str, _disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        pending().await
    }

    async fn open_steam_dlc_page(&self, _game_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn upgrade_status(&self, _game_id: &str) -> ApiResult<UpgradeStatus> {
        pending().await
    }

    async fn run_upgrade(
        &self,
        _game_id: &str,
        _action: UpgradeAction,
    ) -> ApiResult<UpgradeStatus> {
        pending().await
    }

    async fn cancel_upgrade(&self, _game_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        pending().await
    }

    async fn cancel_install_tracking(&self, _id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        pending().await
    }

    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        pending().await
    }

    async fn remove_from_install_queue(&self, _game_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn move_in_install_queue(&self, _game_id: &str, _delta: i32) -> ApiResult<()> {
        pending().await
    }

    async fn pause_install(&self, _game_id: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn resume_install(&self, _game_id: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        Ok(Vec::new())
    }

    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        pending().await
    }

    async fn set_emulator_path(
        &self,
        _emulator_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        pending().await
    }

    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        pending().await
    }

    async fn setup_emulators(&self, _ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        pending().await
    }

    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        pending().await
    }

    async fn import_esde(&self) -> ApiResult<ImportResult> {
        pending().await
    }

    async fn launch_game(
        &self,
        _id: &str,
        _options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        pending().await
    }

    async fn set_launch_default(
        &self,
        _id: &str,
        _option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn find_launch_programs(&self, _id: &str) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        pending().await
    }

    async fn refresh_metadata(
        &self,
        _ids: Option<&[String]>,
        _options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        pending().await
    }

    async fn search_metadata(
        &self,
        _game_id: &str,
        _query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        pending().await
    }

    async fn apply_metadata(
        &self,
        _game_id: &str,
        _candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn get_achievements(&self, _game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        pending().await
    }

    async fn get_steam_screenshots(
        &self,
        _game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        pending().await
    }

    async fn refresh_install_size(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        pending().await
    }

    async fn refresh_live_players(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        pending().await
    }

    async fn refresh_active_players(&self) -> ApiResult<()> {
        pending().await
    }

    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        pending().await
    }

    async fn stop_hltb_times(&self) -> ApiResult<()> {
        pending().await
    }

    async fn set_custom_media(
        &self,
        _game_id: &str,
        _kind: CustomMediaKind,
        _file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        pending().await
    }

    async fn get_settings(&self) -> ApiResult<Settings> {
        pending().await
    }

    async fn update_settings(&self, _patch: SettingsPatch) -> ApiResult<Settings> {
        pending().await
    }

    async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        self.credentials_tested.lock().push((service, credentials));
        Ok(CredentialCheck {
            status: CredentialCheckStatus::Valid,
            message: "IGDB: client ID and secret work".to_string(),
        })
    }

    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        Ok(IgdbLoginStatus { rejected: true })
    }

    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        pending().await
    }

    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        pending().await
    }

    async fn choose_folder(&self, _title: Option<&str>) -> ApiResult<Option<String>> {
        pending().await
    }

    async fn choose_file(&self, _options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        pending().await
    }

    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        pending().await
    }

    async fn set_volume(&self, _level: f64) -> ApiResult<()> {
        pending().await
    }

    async fn set_muted(&self, _muted: bool) -> ApiResult<()> {
        pending().await
    }

    async fn set_brightness(&self, _percent: f64) -> ApiResult<()> {
        pending().await
    }

    async fn set_power_mode(&self, _mode: PowerMode) -> ApiResult<()> {
        pending().await
    }

    async fn power_action(&self, _action: PowerAction) -> ApiResult<()> {
        pending().await
    }

    async fn open_windows_settings(&self, _page: WindowsSettingsPage) -> ApiResult<()> {
        pending().await
    }

    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        pending().await
    }

    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        pending().await
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> ApiResult<()> {
        pending().await
    }

    async fn is_fullscreen(&self) -> ApiResult<bool> {
        pending().await
    }

    async fn open_external(&self, _url: &str) -> ApiResult<()> {
        pending().await
    }

    async fn open_web_viewer(
        &self,
        _kind: SteamLinkKind,
        _app_id: i64,
    ) -> ApiResult<WebViewerState> {
        pending().await
    }

    async fn close_web_viewer(&self) -> ApiResult<()> {
        pending().await
    }

    async fn steam_workshop_check(&self, _game_id: &str) -> ApiResult<Option<bool>> {
        pending().await
    }

    async fn web_viewer_action(&self, _action: WebViewerAction) -> ApiResult<()> {
        pending().await
    }

    async fn scroll_web_viewer(&self, _delta_y: f64) -> ApiResult<()> {
        pending().await
    }

    async fn set_web_viewer_bounds(&self, _bounds: WebViewerBounds) -> ApiResult<()> {
        pending().await
    }

    async fn set_web_viewer_visible(&self, _visible: bool) -> ApiResult<()> {
        pending().await
    }

    async fn open_path(&self, _path: &str) -> ApiResult<()> {
        pending().await
    }

    async fn show_item_in_folder(&self, _path: &str) -> ApiResult<()> {
        pending().await
    }

    async fn open_folders(
        &self,
        _paths: &[String],
        _options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        pending().await
    }

    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        pending().await
    }

    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        pending().await
    }

    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        pending().await
    }

    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        pending().await
    }

    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        pending().await
    }

    async fn peer_party_status(&self, _game_id: &str) -> ApiResult<PeerPartyStatus> {
        pending().await
    }

    async fn play_with_peer_party(
        &self,
        _game_id: &str,
        _options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        pending().await
    }

    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        pending().await
    }

    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        pending().await
    }

    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        pending().await
    }

    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        pending().await
    }

    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        pending().await
    }

    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        pending().await
    }

    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        pending().await
    }

    async fn check_convert(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        Ok(Vec::new())
    }

    async fn choose_convert_paths(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        pending().await
    }

    async fn start_convert(&self, _request: ConvertRequest) -> ApiResult<ConvertStatus> {
        pending().await
    }

    async fn stop_convert(&self) -> ApiResult<()> {
        pending().await
    }

    async fn open_convert_place(&self, _need: ConvertNeed) -> ApiResult<()> {
        pending().await
    }

    async fn get_game_recomps(&self, _game_id: &str) -> ApiResult<Option<GameRecomps>> {
        pending().await
    }

    async fn set_preferred_recomp(&self, _game_id: &str, _recomp_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn install_recomp(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn update_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn set_recomp_version(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn update_all_recomps(&self) -> ApiResult<()> {
        pending().await
    }

    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        pending().await
    }

    async fn uninstall_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn launch_recomp(
        &self,
        _game_id: &str,
        _recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        pending().await
    }

    async fn get_recomp_releases(&self, _recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        pending().await
    }

    async fn get_recomp_readme(&self, _recomp_id: &str) -> ApiResult<String> {
        pending().await
    }

    async fn pick_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        pending().await
    }

    async fn set_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        pending().await
    }

    async fn list_recomp_executables(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        pending().await
    }

    async fn set_recomp_executable(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        pending().await
    }

    async fn pick_recomp_executable(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        pending().await
    }

    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        pending().await
    }

    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        pending().await
    }

    async fn set_recomp_favorite(&self, _recomp_id: &str, _favorite: bool) -> ApiResult<()> {
        pending().await
    }

    async fn add_recomp_to_library(&self, _recomp_id: &str) -> ApiResult<String> {
        pending().await
    }

    async fn check_recomp_repo(&self, _url: &str) -> ApiResult<RecompRepoCheck> {
        pending().await
    }

    async fn add_recomp(&self, _input: RecompAddInput) -> ApiResult<AddRecompResult> {
        pending().await
    }

    async fn remove_added_recomp(&self, _recomp_id: &str, _uninstall: bool) -> ApiResult<()> {
        pending().await
    }

    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        pending().await
    }

    async fn scan_recomp_import(
        &self,
        _paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        pending().await
    }

    async fn import_recomps(
        &self,
        _items: &[RecompImportRequest],
    ) -> ApiResult<RecompImportResult> {
        pending().await
    }

    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        pending().await
    }

    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        pending().await
    }

    async fn set_recomp_auto_update(&self, _recomp_id: &str, _on: bool) -> ApiResult<()> {
        pending().await
    }

    async fn set_recomp_save_paths(
        &self,
        _recomp_id: &str,
        _paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        pending().await
    }

    async fn add_recomp_save_folder(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        pending().await
    }

    async fn get_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        pending().await
    }

    async fn find_recomp_save_folders(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        pending().await
    }

    async fn set_recomp_cloud(&self, _recomp_id: &str, _enabled: bool) -> ApiResult<()> {
        pending().await
    }

    async fn sync_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompCloudState> {
        pending().await
    }

    async fn resolve_recomp_conflict(
        &self,
        _recomp_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        pending().await
    }

    async fn get_pc_saves(&self, _game_id: &str) -> ApiResult<Option<PcSaveView>> {
        pending().await
    }

    async fn inspect_pc_save_folder(
        &self,
        _game_id: &str,
        _path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        pending().await
    }

    async fn set_pc_save_folder(
        &self,
        _game_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<PcSaveView> {
        pending().await
    }

    async fn sync_pc_saves(&self, _game_id: &str) -> ApiResult<PcSaveView> {
        pending().await
    }

    async fn resolve_pc_save_conflict(
        &self,
        _game_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        pending().await
    }

    async fn answer_pc_save_copy(&self, _game_id: &str, _use_: bool) -> ApiResult<PcSaveView> {
        pending().await
    }

    async fn open_recomp_folder(
        &self,
        _recomp_id: &str,
        _which: RecompFolderKind,
    ) -> ApiResult<()> {
        pending().await
    }

    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        pending().await
    }

    async fn answer_recomp_image_offer(
        &self,
        _key: &str,
        _answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        pending().await
    }

    async fn ask_recomp_image_delete(
        &self,
        _game_id: &str,
        _recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        pending().await
    }

    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        pending().await
    }

    async fn answer_recomp_held_image(
        &self,
        _hold_id: &str,
        _answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        pending().await
    }

    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        pending().await
    }

    async fn get_vr_mod_releases(&self, _mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        pending().await
    }

    async fn get_vr_mod_readme(&self, _mod_id: &str) -> ApiResult<String> {
        pending().await
    }

    async fn download_vr_mod(&self, _mod_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn update_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        pending().await
    }

    async fn remove_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn open_vr_mod_folder(&self, _mod_id: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn remove_streaming_client(&self, _client_id: &str) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        pending().await
    }

    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        pending().await
    }

    async fn set_park_hold(&self, _hold: bool) -> ApiResult<()> {
        pending().await
    }

    async fn set_park_resume_state(&self, _state: ParkResumeState) -> ApiResult<()> {
        pending().await
    }

    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        pending().await
    }

    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        pending().await
    }

    async fn pair_streaming_host(&self, _address: &str, _pin: &str) -> ApiResult<PairedHost> {
        pending().await
    }

    async fn remove_streaming_host(&self, _host_id: &str) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn set_streaming_host_address(
        &self,
        _host_id: &str,
        _address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        pending().await
    }

    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        pending().await
    }

    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        pending().await
    }

    async fn stream_game(&self, _game_id: &str, _host_id: Option<&str>) -> ApiResult<()> {
        pending().await
    }

    async fn stop_stream(&self) -> ApiResult<()> {
        pending().await
    }

    async fn set_remote_favorite(&self, _game_id: &str, _favorite: bool) -> ApiResult<()> {
        pending().await
    }

    async fn download_remote_rom(&self, _game_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn cancel_remote_rom_download(&self, _game_id: &str) -> ApiResult<()> {
        pending().await
    }

    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        pending().await
    }

    async fn start_combo_capture(&self) -> ApiResult<()> {
        pending().await
    }

    async fn stop_combo_capture(&self) -> ApiResult<()> {
        pending().await
    }

    async fn open_overlay(&self) -> ApiResult<()> {
        pending().await
    }

    async fn close_overlay(&self) -> ApiResult<()> {
        pending().await
    }

    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        pending().await
    }

    async fn show_play_out(&self) -> ApiResult<()> {
        pending().await
    }

    async fn quit_running_game(&self) -> ApiResult<bool> {
        pending().await
    }

    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        pending().await
    }

    async fn apply_power_profile(
        &self,
        _profile: ApplyPowerProfileChoice,
        _for_game: Option<Option<&str>>,
        _options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        pending().await
    }

    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        pending().await
    }

    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        pending().await
    }

    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        pending().await
    }

    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        pending().await
    }

    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        pending().await
    }

    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        pending().await
    }

    async fn set_display_mode(&self, _mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        pending().await
    }

    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        pending().await
    }

    async fn set_frame_limit(&self, _fps: u32) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn set_frame_limit_sync(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn set_perf_overlay_level(
        &self,
        _level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn set_auto_hdr(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn set_cpu_boost(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        pending().await
    }

    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        pending().await
    }

    async fn set_endurance_gaming(&self, _value: &str) -> ApiResult<IntelGraphicsStatus> {
        pending().await
    }

    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        pending().await
    }

    async fn media_control(&self, _action: MediaAction) -> ApiResult<Option<MediaSession>> {
        pending().await
    }

    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        pending().await
    }

    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        pending().await
    }

    async fn get_steam_friends(
        &self,
        _options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        pending().await
    }

    async fn message_steam_friend(&self, _steam_id: &str) -> ApiResult<()> {
        pending().await
    }

    fn on(&self, listener: EventListener) -> Unsubscribe {
        self.events.subscribe(listener)
    }
}
