//! Part of the port of index.ts (see mod.rs): the `PlayOutApi` the UI gets. Each method waits as long as `mock=slow`
//! says (`withLatency` in the original) and hands over to the part of the mock that has it.

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::api::{
    AddManualGameInput, AddRecompResult, ApiResult, ApplyPowerProfileChoice,
    ApplyPowerProfileOptions, ChooseFileOptions, CustomMediaKind, EventListener,
    GenerateFoldersKind, GenerateFoldersResult, GetSteamFriendsOptions, LaunchGameOptions,
    MetadataSuggestionAction, OpenFoldersOptions, OpenFoldersResult, PlayOutApi,
    RecompAnswerResult, RecompFolderKind, RecompImageOfferAnswer, RefreshMetadataOptions,
    RefreshMetadataResult, RunningGame, SaveConflictKeep, Unsubscribe,
};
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
    OverlayState, PerformanceStatus,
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
    RecompCloudState, RecompExecutables, RecompHeldAnswer, RecompHeldImage, RecompImageOffer,
    RecompImportRequest, RecompImportResult, RecompImportScan, RecompLaunchResult, RecompRelease,
    RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, AppInfo, CredentialCheck, CredentialService, DiscoveredHost,
    EmulatorSetupStatus, EmulatorStatus, GameDetails, GameUserPatch, IgdbLoginStatus,
    ImportOwnedResult, ImportResult, InstallProgress, InstallQueueEntry, InstallResult,
    LaunchResult, LibraryGame, LocalDeleteOptions, LocalDeletePlan, LocalDeleteResult,
    MetadataCandidate, PairedHost, ParkResumeState, PerfSample, PlaySession, PowerAction,
    PowerMode, Ps3UpdateResult, RetroAchievementsStatus, ScanResult, ScreenLibrarySnapshot,
    ScreenRemoteLibrary, ServiceCredentials, Settings, SettingsPatch, SourceId, SourceStatus,
    SteamDlcInfo, SteamDlcResult, SteamScreenshot, StorageDrive, StoreSourceId, StreamingStatus,
    SystemInfo, SystemStatus, UpdateStatus, WindowsSettingsPage,
};
use playout_shared::upgrades::{UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};

use super::{Mock, Parts};
use crate::rt;

/// What `create_mock_api` returns.
pub(super) struct MockApi {
    mock: Arc<Mock>,
    /// Every call waits this long first; 0: not at all.
    latency_ms: u64,
}

impl MockApi {
    pub(super) fn new(mock: Arc<Mock>, latency_ms: u64) -> Self {
        Self { mock, latency_ms }
    }

    /// The mock, once the call has waited.
    async fn mock(&self) -> &Arc<Mock> {
        if self.latency_ms > 0 {
            rt::sleep_ms(self.latency_ms).await;
        }
        &self.mock
    }

    /// The parts of the mock, once the call has waited.
    async fn parts(&self) -> &Parts {
        self.mock().await.parts()
    }
}

#[async_trait]
impl PlayOutApi for MockApi {
    // --- This module -----------------------------------------------------------
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        self.mock().await.get_library().await
    }
    async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>> {
        self.mock().await.get_game(id).await
    }
    async fn get_game_details(&self, id: &str) -> ApiResult<Option<GameDetails>> {
        self.mock().await.get_game_details(id).await
    }
    async fn update_game(&self, id: &str, patch: GameUserPatch) -> ApiResult<LibraryGame> {
        self.mock().await.update_game(id, patch).await
    }
    async fn get_metadata_layers(&self, id: &str) -> ApiResult<MetadataLayers> {
        self.mock().await.get_metadata_layers(id).await
    }
    async fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        self.mock().await.set_metadata_edit(id, edit, clear).await
    }
    async fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        self.mock().await.clear_metadata_edit(id, fields).await
    }
    async fn remove_game(&self, id: &str) -> ApiResult<()> {
        self.mock().await.remove_game(id).await
    }
    async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan> {
        self.mock().await.get_local_delete_plan(id).await
    }
    async fn delete_game_locally(
        &self,
        id: &str,
        options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        self.mock().await.delete_game_locally(id, options).await
    }
    async fn update_ps3_game(&self, game_id: &str) -> ApiResult<Ps3UpdateResult> {
        self.mock().await.update_ps3_game(game_id).await
    }
    async fn get_sessions(&self, game_id: &str) -> ApiResult<Vec<PlaySession>> {
        self.mock().await.get_sessions(game_id).await
    }
    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        self.mock().await.get_sources().await
    }
    async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        self.mock().await.scan_sources(ids).await
    }
    async fn generate_folders(
        &self,
        kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        self.mock().await.generate_folders(kind).await
    }
    async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        self.mock().await.plan_emulation_move(request).await
    }
    async fn start_emulation_move(
        &self,
        to: &str,
        mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        self.mock().await.start_emulation_move(to, mode).await
    }
    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        self.mock().await.cancel_emulation_move().await
    }
    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        self.mock().await.get_emulation_folder_offer().await
    }
    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        self.mock().await.answer_emulation_folder_offer().await
    }
    async fn add_manual_game(&self, input: AddManualGameInput) -> ApiResult<LibraryGame> {
        self.mock().await.add_manual_game(input).await
    }
    async fn add_games_from_folder(&self, folder: &str) -> ApiResult<Vec<LibraryGame>> {
        self.mock().await.add_games_from_folder(folder).await
    }
    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        self.mock().await.get_accounts().await
    }
    async fn sign_in(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.mock().await.sign_in(source).await
    }
    async fn sign_out(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.mock().await.sign_out(source).await
    }
    async fn import_owned(
        &self,
        sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        self.mock().await.import_owned(sources).await
    }
    async fn install_game(&self, id: &str) -> ApiResult<InstallResult> {
        self.mock().await.install_game(id).await
    }
    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        self.mock().await.get_storage_drives().await
    }
    async fn cancel_install_tracking(&self, id: &str) -> ApiResult<()> {
        self.mock().await.cancel_install_tracking(id).await
    }
    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        self.mock().await.get_installs().await
    }
    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        self.mock().await.get_install_queue().await
    }
    async fn remove_from_install_queue(&self, game_id: &str) -> ApiResult<()> {
        self.mock().await.remove_from_install_queue(game_id).await
    }
    async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()> {
        self.mock()
            .await
            .move_in_install_queue(game_id, delta)
            .await
    }
    async fn pause_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        self.mock().await.pause_install(game_id).await
    }
    async fn resume_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        self.mock().await.resume_install(game_id).await
    }
    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        self.mock().await.get_systems().await
    }
    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        self.mock().await.get_emulators().await
    }
    async fn set_emulator_path(
        &self,
        emulator_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        self.mock().await.set_emulator_path(emulator_id, path).await
    }
    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        self.mock().await.get_emulator_setup().await
    }
    async fn setup_emulators(&self, ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        self.mock().await.setup_emulators(ids).await
    }
    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        self.mock().await.update_emulators().await
    }
    async fn import_esde(&self) -> ApiResult<ImportResult> {
        self.mock().await.import_esde().await
    }
    async fn launch_game(
        &self,
        id: &str,
        options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        self.mock().await.launch_game(id, options).await
    }
    async fn set_launch_default(
        &self,
        id: &str,
        option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        self.mock().await.set_launch_default(id, option_id).await
    }
    async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame> {
        self.mock().await.find_launch_programs(id).await
    }
    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        self.mock().await.get_running_game().await
    }
    async fn refresh_metadata(
        &self,
        ids: Option<&[String]>,
        options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        self.mock().await.refresh_metadata(ids, options).await
    }
    async fn search_metadata(
        &self,
        game_id: &str,
        query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        self.mock().await.search_metadata(game_id, query).await
    }
    async fn apply_metadata(
        &self,
        game_id: &str,
        candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        self.mock().await.apply_metadata(game_id, candidate).await
    }
    async fn get_achievements(&self, game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        self.mock().await.get_achievements(game_id).await
    }
    async fn get_steam_screenshots(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        self.mock().await.get_steam_screenshots(game_id).await
    }
    async fn refresh_install_size(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        self.mock().await.refresh_install_size(game_id).await
    }
    async fn refresh_live_players(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        self.mock().await.refresh_live_players(game_id).await
    }
    async fn refresh_active_players(&self) -> ApiResult<()> {
        self.mock().await.refresh_active_players().await
    }
    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        self.mock().await.refresh_hltb_times().await
    }
    async fn stop_hltb_times(&self) -> ApiResult<()> {
        self.mock().await.stop_hltb_times().await
    }
    async fn set_custom_media(
        &self,
        game_id: &str,
        kind: CustomMediaKind,
        file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        self.mock()
            .await
            .set_custom_media(game_id, kind, file_path)
            .await
    }
    async fn get_settings(&self) -> ApiResult<Settings> {
        self.mock().await.get_settings().await
    }
    async fn update_settings(&self, patch: SettingsPatch) -> ApiResult<Settings> {
        self.mock().await.update_settings(patch).await
    }
    async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        self.mock()
            .await
            .test_credentials(service, credentials)
            .await
    }
    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        self.mock().await.get_igdb_login_status().await
    }
    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        self.mock().await.get_retro_achievements_status().await
    }
    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        self.mock().await.sync_retro_achievements().await
    }
    async fn choose_folder(&self, title: Option<&str>) -> ApiResult<Option<String>> {
        self.mock().await.choose_folder(title).await
    }
    async fn choose_file(&self, options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        self.mock().await.choose_file(options).await
    }
    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        self.mock().await.get_system_status().await
    }
    async fn set_volume(&self, level: f64) -> ApiResult<()> {
        self.mock().await.set_volume(level).await
    }
    async fn set_muted(&self, muted: bool) -> ApiResult<()> {
        self.mock().await.set_muted(muted).await
    }
    async fn set_brightness(&self, percent: f64) -> ApiResult<()> {
        self.mock().await.set_brightness(percent).await
    }
    async fn set_power_mode(&self, mode: PowerMode) -> ApiResult<()> {
        self.mock().await.set_power_mode(mode).await
    }
    async fn power_action(&self, action: PowerAction) -> ApiResult<()> {
        self.mock().await.power_action(action).await
    }
    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> ApiResult<()> {
        self.mock().await.open_windows_settings(page).await
    }
    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        self.mock().await.get_perf_sample().await
    }
    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        self.mock().await.get_app_info().await
    }
    async fn set_fullscreen(&self, fullscreen: bool) -> ApiResult<()> {
        self.mock().await.set_fullscreen(fullscreen).await
    }
    async fn is_fullscreen(&self) -> ApiResult<bool> {
        self.mock().await.is_fullscreen().await
    }
    async fn open_external(&self, url: &str) -> ApiResult<()> {
        self.mock().await.open_external(url).await
    }
    async fn steam_workshop_check(&self, game_id: &str) -> ApiResult<Option<bool>> {
        self.mock().await.steam_workshop_check(game_id).await
    }
    async fn open_path(&self, path: &str) -> ApiResult<()> {
        self.mock().await.open_path(path).await
    }
    async fn show_item_in_folder(&self, path: &str) -> ApiResult<()> {
        self.mock().await.show_item_in_folder(path).await
    }
    async fn open_folders(
        &self,
        paths: &[String],
        options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        self.mock().await.open_folders(paths, options).await
    }
    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        self.mock().await.show_touch_keyboard().await
    }
    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        self.mock().await.get_update_status().await
    }
    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        self.mock().await.check_for_updates().await
    }
    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        self.mock().await.download_update().await
    }
    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        self.mock().await.install_update().await
    }
    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        self.mock().await.get_convert_status().await
    }
    async fn check_convert(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        self.mock().await.check_convert(request).await
    }
    async fn choose_convert_paths(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        self.mock().await.choose_convert_paths(request).await
    }
    async fn start_convert(&self, request: ConvertRequest) -> ApiResult<ConvertStatus> {
        self.mock().await.start_convert(request).await
    }
    async fn stop_convert(&self) -> ApiResult<()> {
        self.mock().await.stop_convert().await
    }
    async fn open_convert_place(&self, need: ConvertNeed) -> ApiResult<()> {
        self.mock().await.open_convert_place(need).await
    }
    async fn set_park_hold(&self, hold: bool) -> ApiResult<()> {
        self.mock().await.set_park_hold(hold).await
    }
    async fn set_park_resume_state(&self, state: ParkResumeState) -> ApiResult<()> {
        self.mock().await.set_park_resume_state(state).await
    }
    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        self.mock().await.take_park_resume_state().await
    }
    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        self.mock().await.take_parked_notices().await
    }
    async fn download_remote_rom(&self, game_id: &str) -> ApiResult<()> {
        self.mock().await.download_remote_rom(game_id).await
    }
    async fn cancel_remote_rom_download(&self, game_id: &str) -> ApiResult<()> {
        self.mock().await.cancel_remote_rom_download(game_id).await
    }

    // --- streaming.rs ----------------------------------------------------------
    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .get_streaming_status()
            .await
    }
    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .start_streaming_pairing()
            .await
    }
    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .cancel_streaming_pairing()
            .await
    }
    async fn remove_streaming_client(&self, client_id: &str) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .remove_streaming_client(client_id)
            .await
    }
    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        self.parts()
            .await
            .streaming
            .api
            .find_streaming_hosts()
            .await
    }
    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        self.parts().await.streaming.api.first_start_hosts().await
    }
    async fn pair_streaming_host(&self, address: &str, pin: &str) -> ApiResult<PairedHost> {
        self.parts()
            .await
            .streaming
            .api
            .pair_streaming_host(address, pin)
            .await
    }
    async fn remove_streaming_host(&self, host_id: &str) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .remove_streaming_host(host_id)
            .await
    }
    async fn set_streaming_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        self.parts()
            .await
            .streaming
            .api
            .set_streaming_host_address(host_id, address)
            .await
    }
    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        self.parts().await.streaming.api.get_remote_library().await
    }
    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        self.parts()
            .await
            .streaming
            .api
            .refresh_remote_library()
            .await
    }
    async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> ApiResult<()> {
        self.parts()
            .await
            .streaming
            .api
            .stream_game(game_id, host_id)
            .await
    }
    async fn stop_stream(&self) -> ApiResult<()> {
        self.parts().await.streaming.api.stop_stream().await
    }
    async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()> {
        self.parts()
            .await
            .streaming
            .api
            .set_remote_favorite(game_id, favorite)
            .await
    }

    // --- overlay.rs ------------------------------------------------------------
    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        self.parts()
            .await
            .overlay
            .api
            .get_home_button_status()
            .await
    }
    async fn start_combo_capture(&self) -> ApiResult<()> {
        self.parts().await.overlay.api.start_combo_capture().await
    }
    async fn stop_combo_capture(&self) -> ApiResult<()> {
        self.parts().await.overlay.api.stop_combo_capture().await
    }
    async fn open_overlay(&self) -> ApiResult<()> {
        self.parts().await.overlay.api.open_overlay().await
    }
    async fn close_overlay(&self) -> ApiResult<()> {
        self.parts().await.overlay.api.close_overlay().await
    }
    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        self.parts().await.overlay.api.get_overlay_state().await
    }
    async fn show_play_out(&self) -> ApiResult<()> {
        self.parts().await.overlay.api.show_play_out().await
    }
    async fn quit_running_game(&self) -> ApiResult<bool> {
        self.parts().await.overlay.api.quit_running_game().await
    }
    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        self.parts()
            .await
            .overlay
            .api
            .get_performance_status()
            .await
    }
    async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        self.parts()
            .await
            .overlay
            .api
            .apply_power_profile(profile, for_game, options)
            .await
    }
    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        self.parts().await.overlay.api.install_power_helper().await
    }
    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        self.parts().await.overlay.api.remove_power_helper().await
    }
    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        self.parts().await.overlay.api.get_memory_status().await
    }
    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        self.parts()
            .await
            .overlay
            .api
            .get_controller_wake_status()
            .await
    }
    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        self.parts().await.overlay.api.free_memory_now().await
    }
    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        self.parts().await.overlay.api.get_display_status().await
    }
    async fn set_display_mode(&self, mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        self.parts().await.overlay.api.set_display_mode(mode).await
    }
    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        self.parts().await.overlay.api.get_overlay_extras().await
    }
    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        self.parts().await.overlay.api.get_live_stats().await
    }
    async fn set_frame_limit(&self, fps: u32) -> ApiResult<OverlayExtrasStatus> {
        self.parts().await.overlay.api.set_frame_limit(fps).await
    }
    async fn set_frame_limit_sync(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.parts()
            .await
            .overlay
            .api
            .set_frame_limit_sync(enabled)
            .await
    }
    async fn set_perf_overlay_level(
        &self,
        level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        self.parts()
            .await
            .overlay
            .api
            .set_perf_overlay_level(level)
            .await
    }
    async fn set_auto_hdr(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.parts().await.overlay.api.set_auto_hdr(enabled).await
    }
    async fn set_cpu_boost(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.parts().await.overlay.api.set_cpu_boost(enabled).await
    }
    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        self.parts().await.overlay.api.get_intel_graphics().await
    }
    async fn set_endurance_gaming(&self, value: &str) -> ApiResult<IntelGraphicsStatus> {
        self.parts()
            .await
            .overlay
            .api
            .set_endurance_gaming(value)
            .await
    }
    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        self.parts().await.overlay.api.get_media_session().await
    }
    async fn media_control(&self, action: MediaAction) -> ApiResult<Option<MediaSession>> {
        self.parts().await.overlay.api.media_control(action).await
    }
    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        self.parts().await.overlay.api.get_music_library().await
    }
    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        self.parts().await.overlay.api.choose_music_folder().await
    }

    // --- friends.rs ------------------------------------------------------------
    async fn get_steam_friends(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        self.parts()
            .await
            .friends
            .api
            .get_steam_friends(options)
            .await
    }
    async fn message_steam_friend(&self, steam_id: &str) -> ApiResult<()> {
        self.parts()
            .await
            .friends
            .api
            .message_steam_friend(steam_id)
            .await
    }

    // --- web_viewer.rs ---------------------------------------------------------
    async fn open_web_viewer(&self, kind: SteamLinkKind, app_id: i64) -> ApiResult<WebViewerState> {
        self.parts()
            .await
            .web_viewer
            .api
            .open_web_viewer(kind, app_id)
            .await
    }
    async fn close_web_viewer(&self) -> ApiResult<()> {
        self.parts().await.web_viewer.api.close_web_viewer().await
    }
    async fn web_viewer_action(&self, action: WebViewerAction) -> ApiResult<()> {
        self.parts()
            .await
            .web_viewer
            .api
            .web_viewer_action(action)
            .await
    }
    async fn scroll_web_viewer(&self, delta_y: f64) -> ApiResult<()> {
        self.parts()
            .await
            .web_viewer
            .api
            .scroll_web_viewer(delta_y)
            .await
    }
    async fn set_web_viewer_bounds(&self, bounds: WebViewerBounds) -> ApiResult<()> {
        self.parts()
            .await
            .web_viewer
            .api
            .set_web_viewer_bounds(bounds)
            .await
    }
    async fn set_web_viewer_visible(&self, visible: bool) -> ApiResult<()> {
        self.parts()
            .await
            .web_viewer
            .api
            .set_web_viewer_visible(visible)
            .await
    }

    // --- recomp.rs -------------------------------------------------------------
    async fn get_game_recomps(&self, game_id: &str) -> ApiResult<Option<GameRecomps>> {
        self.parts()
            .await
            .recomp
            .api
            .get_game_recomps(game_id)
            .await
    }
    async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .set_preferred_recomp(game_id, recomp_id)
            .await
    }
    async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .install_recomp(recomp_id, tag)
            .await
    }
    async fn update_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        self.parts().await.recomp.api.update_recomp(recomp_id).await
    }
    async fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_version(recomp_id, tag)
            .await
    }
    async fn update_all_recomps(&self) -> ApiResult<()> {
        self.parts().await.recomp.api.update_all_recomps().await
    }
    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        self.parts().await.recomp.api.check_recomp_updates().await
    }
    async fn uninstall_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .uninstall_recomp(recomp_id)
            .await
    }
    async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        self.parts()
            .await
            .recomp
            .api
            .launch_recomp(game_id, recomp_id)
            .await
    }
    async fn get_recomp_releases(&self, recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        self.parts()
            .await
            .recomp
            .api
            .get_recomp_releases(recomp_id)
            .await
    }
    async fn get_recomp_readme(&self, recomp_id: &str) -> ApiResult<String> {
        self.parts()
            .await
            .recomp
            .api
            .get_recomp_readme(recomp_id)
            .await
    }
    async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        self.parts()
            .await
            .recomp
            .api
            .pick_recomp_game_file(game_id, recomp_id, need_id)
            .await
    }
    async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_game_file(game_id, recomp_id, need_id, path)
            .await
    }
    async fn list_recomp_executables(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        self.parts()
            .await
            .recomp
            .api
            .list_recomp_executables(recomp_id)
            .await
    }
    async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_executable(recomp_id, path)
            .await
    }
    async fn pick_recomp_executable(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        self.parts()
            .await
            .recomp
            .api
            .pick_recomp_executable(recomp_id)
            .await
    }
    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        self.parts().await.recomp.api.get_recomp_settings().await
    }
    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        self.parts().await.recomp.api.browse_recomps().await
    }
    async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_favorite(recomp_id, favorite)
            .await
    }
    async fn add_recomp_to_library(&self, recomp_id: &str) -> ApiResult<String> {
        self.parts()
            .await
            .recomp
            .api
            .add_recomp_to_library(recomp_id)
            .await
    }
    async fn check_recomp_repo(&self, url: &str) -> ApiResult<RecompRepoCheck> {
        self.parts().await.recomp.api.check_recomp_repo(url).await
    }
    async fn add_recomp(&self, input: RecompAddInput) -> ApiResult<AddRecompResult> {
        self.parts().await.recomp.api.add_recomp(input).await
    }
    async fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .remove_added_recomp(recomp_id, uninstall)
            .await
    }
    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        self.parts().await.recomp.api.read_recomp_clipboard().await
    }
    async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        self.parts()
            .await
            .recomp
            .api
            .scan_recomp_import(paths)
            .await
    }
    async fn import_recomps(&self, items: &[RecompImportRequest]) -> ApiResult<RecompImportResult> {
        self.parts().await.recomp.api.import_recomps(items).await
    }
    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        self.parts().await.recomp.api.cancel_recomp_import().await
    }
    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        self.parts().await.recomp.api.refresh_recomp_catalog().await
    }
    async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_auto_update(recomp_id, on)
            .await
    }
    async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_save_paths(recomp_id, paths)
            .await
    }
    async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        self.parts()
            .await
            .recomp
            .api
            .add_recomp_save_folder(recomp_id, path)
            .await
    }
    async fn get_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        self.parts()
            .await
            .recomp
            .api
            .get_recomp_saves(recomp_id)
            .await
    }
    async fn find_recomp_save_folders(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        self.parts()
            .await
            .recomp
            .api
            .find_recomp_save_folders(recomp_id)
            .await
    }
    async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .set_recomp_cloud(recomp_id, enabled)
            .await
    }
    async fn sync_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompCloudState> {
        self.parts()
            .await
            .recomp
            .api
            .sync_recomp_saves(recomp_id)
            .await
    }
    async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        self.parts()
            .await
            .recomp
            .api
            .resolve_recomp_conflict(recomp_id, keep)
            .await
    }
    async fn open_recomp_folder(&self, recomp_id: &str, which: RecompFolderKind) -> ApiResult<()> {
        self.parts()
            .await
            .recomp
            .api
            .open_recomp_folder(recomp_id, which)
            .await
    }
    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        self.parts()
            .await
            .recomp
            .api
            .get_recomp_image_offers()
            .await
    }
    async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        self.parts()
            .await
            .recomp
            .api
            .answer_recomp_image_offer(key, answer)
            .await
    }
    async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        self.parts()
            .await
            .recomp
            .api
            .ask_recomp_image_delete(game_id, recomp_id)
            .await
    }
    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        self.parts().await.recomp.api.get_recomp_held_images().await
    }
    async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        self.parts()
            .await
            .recomp
            .api
            .answer_recomp_held_image(hold_id, answer)
            .await
    }

    // --- vr_mods.rs ------------------------------------------------------------
    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        self.parts().await.vr_mods.api.get_vr_mods().await
    }
    async fn get_vr_mod_releases(&self, mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        self.parts()
            .await
            .vr_mods
            .api
            .get_vr_mod_releases(mod_id)
            .await
    }
    async fn get_vr_mod_readme(&self, mod_id: &str) -> ApiResult<String> {
        self.parts()
            .await
            .vr_mods
            .api
            .get_vr_mod_readme(mod_id)
            .await
    }
    async fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.parts()
            .await
            .vr_mods
            .api
            .download_vr_mod(mod_id, tag)
            .await
    }
    async fn update_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        self.parts().await.vr_mods.api.update_vr_mod(mod_id).await
    }
    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        self.parts().await.vr_mods.api.check_vr_mod_updates().await
    }
    async fn remove_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        self.parts().await.vr_mods.api.remove_vr_mod(mod_id).await
    }
    async fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> ApiResult<()> {
        self.parts()
            .await
            .vr_mods
            .api
            .open_vr_mod_folder(mod_id)
            .await
    }

    // --- steam_dlc.rs ----------------------------------------------------------
    async fn steam_dlc(&self, game_id: &str) -> ApiResult<SteamDlcInfo> {
        self.parts().await.steam_dlc.api.steam_dlc(game_id).await
    }
    async fn set_steam_dlc(&self, game_id: &str, disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        self.parts()
            .await
            .steam_dlc
            .api
            .set_steam_dlc(game_id, disabled)
            .await
    }
    async fn open_steam_dlc_page(&self, game_id: &str) -> ApiResult<()> {
        self.parts()
            .await
            .steam_dlc
            .api
            .open_steam_dlc_page(game_id)
            .await
    }

    // --- upgrades.rs -----------------------------------------------------------
    async fn upgrade_status(&self, game_id: &str) -> ApiResult<UpgradeStatus> {
        self.parts()
            .await
            .upgrades
            .api
            .upgrade_status(game_id)
            .await
    }
    async fn run_upgrade(&self, game_id: &str, action: UpgradeAction) -> ApiResult<UpgradeStatus> {
        self.parts()
            .await
            .upgrades
            .api
            .run_upgrade(game_id, action)
            .await
    }
    async fn cancel_upgrade(&self, game_id: &str) -> ApiResult<()> {
        self.parts()
            .await
            .upgrades
            .api
            .cancel_upgrade(game_id)
            .await
    }

    // --- pc_saves.rs -----------------------------------------------------------
    async fn get_pc_saves(&self, game_id: &str) -> ApiResult<Option<PcSaveView>> {
        self.parts().await.pc_saves.api.get_pc_saves(game_id).await
    }
    async fn inspect_pc_save_folder(
        &self,
        game_id: &str,
        path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        self.parts()
            .await
            .pc_saves
            .api
            .inspect_pc_save_folder(game_id, path)
            .await
    }
    async fn set_pc_save_folder(&self, game_id: &str, path: Option<&str>) -> ApiResult<PcSaveView> {
        self.parts()
            .await
            .pc_saves
            .api
            .set_pc_save_folder(game_id, path)
            .await
    }
    async fn sync_pc_saves(&self, game_id: &str) -> ApiResult<PcSaveView> {
        self.parts().await.pc_saves.api.sync_pc_saves(game_id).await
    }
    async fn resolve_pc_save_conflict(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        self.parts()
            .await
            .pc_saves
            .api
            .resolve_pc_save_conflict(game_id, keep)
            .await
    }
    async fn answer_pc_save_copy(&self, game_id: &str, use_: bool) -> ApiResult<PcSaveView> {
        self.parts()
            .await
            .pc_saves
            .api
            .answer_pc_save_copy(game_id, use_)
            .await
    }

    // --- peerparty.rs ----------------------------------------------------------
    async fn peer_party_status(&self, game_id: &str) -> ApiResult<PeerPartyStatus> {
        self.parts()
            .await
            .peer_party
            .api
            .peer_party_status(game_id)
            .await
    }
    async fn play_with_peer_party(
        &self,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        self.parts()
            .await
            .peer_party
            .api
            .play_with_peer_party(game_id, options)
            .await
    }
    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        self.parts()
            .await
            .peer_party
            .api
            .peer_party_compatible()
            .await
    }
    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        self.parts().await.peer_party.api.peer_party_session().await
    }
    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        self.parts()
            .await
            .peer_party
            .api
            .peer_party_offline_status()
            .await
    }
    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        self.parts()
            .await
            .peer_party
            .api
            .peer_party_offline_refresh()
            .await
    }
    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        self.parts().await.peer_party.api.peer_party_overlay().await
    }
    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        self.parts().await.peer_party.api.peer_party_invite().await
    }

    // --- metadata_cloud.rs -----------------------------------------------------
    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .get_metadata_cloud_status()
            .await
    }
    async fn set_metadata_cloud_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .set_metadata_cloud_config(patch)
            .await
    }
    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .check_metadata_cloud_token()
            .await
    }
    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .sync_metadata_cloud()
            .await
    }
    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .list_metadata_suggestions()
            .await
    }
    async fn resolve_metadata_suggestion(
        &self,
        number: i64,
        action: MetadataSuggestionAction,
        head_sha: &str,
    ) -> ApiResult<()> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .resolve_metadata_suggestion(number, action, head_sha)
            .await
    }
    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        self.parts()
            .await
            .metadata_cloud
            .api
            .share_metadata_relay_url()
            .await
    }

    // --- events ----------------------------------------------------------------

    // PORT-NOTE: the original subscribed to one event name and only ran the system status ticker while 'system:status'
    // had a listener; here one listener gets every event, so the ticker runs while anybody listens.
    fn on(&self, listener: EventListener) -> Unsubscribe {
        let off = self.mock.emitter.on_any(listener);
        self.mock.start_status_ticker();
        let mock = self.mock.clone();
        Box::new(move || {
            off();
            mock.stop_status_ticker_when_idle();
        })
    }
}
