// Every invokable method of the API, handed to the backend: what `ipcRenderer.invoke(channel, ...args)` was for each
// method of the preload bridge. Each one copies its arguments and goes through `WindowApi::call` (window_api.rs).
// The list follows `playout_shared::api::PlayOutApi`: the compiler refuses this file when a method is missing.

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::api::{
    AddManualGameInput, AddRecompResult, ApplyPowerProfileChoice, ApplyPowerProfileOptions,
    ChooseFileOptions, CustomMediaKind, GenerateFoldersKind, GenerateFoldersResult,
    GetSteamFriendsOptions, LaunchGameOptions, MetadataSuggestionAction, OpenFoldersOptions,
    OpenFoldersResult, RecompAnswerResult, RecompFolderKind, RecompImageOfferAnswer,
    RefreshMetadataOptions, RefreshMetadataResult, RunningGame, SaveConflictKeep,
};
use playout_shared::api::{ApiMethod, ApiResult, EventListener, PlayOutApi, Unsubscribe};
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

use crate::window_api::WindowApi;

#[async_trait]
impl PlayOutApi for WindowApi {
    fn on(&self, listener: EventListener) -> Unsubscribe {
        self.hub().subscribe(listener)
    }

    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        self.call(ApiMethod::GetLibrary, move |api| async move {
            api.get_library().await
        })
        .await
    }

    async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>> {
        let id = id.to_string();
        self.call(ApiMethod::GetGame, move |api| async move {
            api.get_game(&id).await
        })
        .await
    }

    async fn get_game_details(&self, id: &str) -> ApiResult<Option<GameDetails>> {
        let id = id.to_string();
        self.call(ApiMethod::GetGameDetails, move |api| async move {
            api.get_game_details(&id).await
        })
        .await
    }

    async fn update_game(&self, id: &str, patch: GameUserPatch) -> ApiResult<LibraryGame> {
        let id = id.to_string();
        self.call(ApiMethod::UpdateGame, move |api| async move {
            api.update_game(&id, patch).await
        })
        .await
    }

    async fn get_metadata_layers(&self, id: &str) -> ApiResult<MetadataLayers> {
        let id = id.to_string();
        self.call(ApiMethod::GetMetadataLayers, move |api| async move {
            api.get_metadata_layers(&id).await
        })
        .await
    }

    async fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        let id = id.to_string();
        let clear = clear.map(<[_]>::to_vec);
        self.call(ApiMethod::SetMetadataEdit, move |api| async move {
            api.set_metadata_edit(&id, edit, clear.as_deref()).await
        })
        .await
    }

    async fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        let id = id.to_string();
        let fields = fields.map(<[_]>::to_vec);
        self.call(ApiMethod::ClearMetadataEdit, move |api| async move {
            api.clear_metadata_edit(&id, fields.as_deref()).await
        })
        .await
    }

    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        self.call(ApiMethod::GetMetadataCloudStatus, move |api| async move {
            api.get_metadata_cloud_status().await
        })
        .await
    }

    async fn set_metadata_cloud_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        self.call(ApiMethod::SetMetadataCloudConfig, move |api| async move {
            api.set_metadata_cloud_config(patch).await
        })
        .await
    }

    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        self.call(ApiMethod::CheckMetadataCloudToken, move |api| async move {
            api.check_metadata_cloud_token().await
        })
        .await
    }

    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        self.call(ApiMethod::SyncMetadataCloud, move |api| async move {
            api.sync_metadata_cloud().await
        })
        .await
    }

    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        self.call(ApiMethod::ListMetadataSuggestions, move |api| async move {
            api.list_metadata_suggestions().await
        })
        .await
    }

    async fn resolve_metadata_suggestion(
        &self,
        number: i64,
        action: MetadataSuggestionAction,
        head_sha: &str,
    ) -> ApiResult<()> {
        let head_sha = head_sha.to_string();
        self.call(
            ApiMethod::ResolveMetadataSuggestion,
            move |api| async move {
                api.resolve_metadata_suggestion(number, action, &head_sha)
                    .await
            },
        )
        .await
    }

    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        self.call(ApiMethod::ShareMetadataRelayUrl, move |api| async move {
            api.share_metadata_relay_url().await
        })
        .await
    }

    async fn remove_game(&self, id: &str) -> ApiResult<()> {
        let id = id.to_string();
        self.call(ApiMethod::RemoveGame, move |api| async move {
            api.remove_game(&id).await
        })
        .await
    }

    async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan> {
        let id = id.to_string();
        self.call(ApiMethod::GetLocalDeletePlan, move |api| async move {
            api.get_local_delete_plan(&id).await
        })
        .await
    }

    async fn delete_game_locally(
        &self,
        id: &str,
        options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        let id = id.to_string();
        self.call(ApiMethod::DeleteGameLocally, move |api| async move {
            api.delete_game_locally(&id, options).await
        })
        .await
    }

    async fn update_ps3_game(&self, game_id: &str) -> ApiResult<Ps3UpdateResult> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::UpdatePs3Game, move |api| async move {
            api.update_ps3_game(&game_id).await
        })
        .await
    }

    async fn get_sessions(&self, game_id: &str) -> ApiResult<Vec<PlaySession>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::GetSessions, move |api| async move {
            api.get_sessions(&game_id).await
        })
        .await
    }

    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        self.call(ApiMethod::GetSources, move |api| async move {
            api.get_sources().await
        })
        .await
    }

    async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        let ids = ids.map(<[_]>::to_vec);
        self.call(ApiMethod::ScanSources, move |api| async move {
            api.scan_sources(ids.as_deref()).await
        })
        .await
    }

    async fn generate_folders(
        &self,
        kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        self.call(ApiMethod::GenerateFolders, move |api| async move {
            api.generate_folders(kind).await
        })
        .await
    }

    async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        self.call(ApiMethod::PlanEmulationMove, move |api| async move {
            api.plan_emulation_move(request).await
        })
        .await
    }

    async fn start_emulation_move(
        &self,
        to: &str,
        mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        let to = to.to_string();
        self.call(ApiMethod::StartEmulationMove, move |api| async move {
            api.start_emulation_move(&to, mode).await
        })
        .await
    }

    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        self.call(ApiMethod::CancelEmulationMove, move |api| async move {
            api.cancel_emulation_move().await
        })
        .await
    }

    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        self.call(ApiMethod::GetEmulationFolderOffer, move |api| async move {
            api.get_emulation_folder_offer().await
        })
        .await
    }

    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        self.call(
            ApiMethod::AnswerEmulationFolderOffer,
            move |api| async move { api.answer_emulation_folder_offer().await },
        )
        .await
    }

    async fn add_manual_game(&self, input: AddManualGameInput) -> ApiResult<LibraryGame> {
        self.call(ApiMethod::AddManualGame, move |api| async move {
            api.add_manual_game(input).await
        })
        .await
    }

    async fn add_games_from_folder(&self, folder: &str) -> ApiResult<Vec<LibraryGame>> {
        let folder = folder.to_string();
        self.call(ApiMethod::AddGamesFromFolder, move |api| async move {
            api.add_games_from_folder(&folder).await
        })
        .await
    }

    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        self.call(ApiMethod::GetAccounts, move |api| async move {
            api.get_accounts().await
        })
        .await
    }

    async fn sign_in(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.call(ApiMethod::SignIn, move |api| async move {
            api.sign_in(source).await
        })
        .await
    }

    async fn sign_out(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        self.call(ApiMethod::SignOut, move |api| async move {
            api.sign_out(source).await
        })
        .await
    }

    async fn import_owned(
        &self,
        sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        let sources = sources.map(<[_]>::to_vec);
        self.call(ApiMethod::ImportOwned, move |api| async move {
            api.import_owned(sources.as_deref()).await
        })
        .await
    }

    async fn install_game(&self, id: &str) -> ApiResult<InstallResult> {
        let id = id.to_string();
        self.call(ApiMethod::InstallGame, move |api| async move {
            api.install_game(&id).await
        })
        .await
    }

    async fn steam_dlc(&self, game_id: &str) -> ApiResult<SteamDlcInfo> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::SteamDlc, move |api| async move {
            api.steam_dlc(&game_id).await
        })
        .await
    }

    async fn set_steam_dlc(&self, game_id: &str, disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        let game_id = game_id.to_string();
        let disabled = disabled.to_vec();
        self.call(ApiMethod::SetSteamDlc, move |api| async move {
            api.set_steam_dlc(&game_id, &disabled).await
        })
        .await
    }

    async fn open_steam_dlc_page(&self, game_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::OpenSteamDlcPage, move |api| async move {
            api.open_steam_dlc_page(&game_id).await
        })
        .await
    }

    async fn upgrade_status(&self, game_id: &str) -> ApiResult<UpgradeStatus> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::UpgradeStatus, move |api| async move {
            api.upgrade_status(&game_id).await
        })
        .await
    }

    async fn run_upgrade(&self, game_id: &str, action: UpgradeAction) -> ApiResult<UpgradeStatus> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::RunUpgrade, move |api| async move {
            api.run_upgrade(&game_id, action).await
        })
        .await
    }

    async fn cancel_upgrade(&self, game_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::CancelUpgrade, move |api| async move {
            api.cancel_upgrade(&game_id).await
        })
        .await
    }

    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        self.call(ApiMethod::GetStorageDrives, move |api| async move {
            api.get_storage_drives().await
        })
        .await
    }

    async fn cancel_install_tracking(&self, id: &str) -> ApiResult<()> {
        let id = id.to_string();
        self.call(ApiMethod::CancelInstallTracking, move |api| async move {
            api.cancel_install_tracking(&id).await
        })
        .await
    }

    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        self.call(ApiMethod::GetInstalls, move |api| async move {
            api.get_installs().await
        })
        .await
    }

    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        self.call(ApiMethod::GetInstallQueue, move |api| async move {
            api.get_install_queue().await
        })
        .await
    }

    async fn remove_from_install_queue(&self, game_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::RemoveFromInstallQueue, move |api| async move {
            api.remove_from_install_queue(&game_id).await
        })
        .await
    }

    async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::MoveInInstallQueue, move |api| async move {
            api.move_in_install_queue(&game_id, delta).await
        })
        .await
    }

    async fn pause_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        let game_id = game_id.map(str::to_string);
        self.call(ApiMethod::PauseInstall, move |api| async move {
            api.pause_install(game_id.as_deref()).await
        })
        .await
    }

    async fn resume_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        let game_id = game_id.map(str::to_string);
        self.call(ApiMethod::ResumeInstall, move |api| async move {
            api.resume_install(game_id.as_deref()).await
        })
        .await
    }

    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        self.call(ApiMethod::GetSystems, move |api| async move {
            api.get_systems().await
        })
        .await
    }

    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        self.call(ApiMethod::GetEmulators, move |api| async move {
            api.get_emulators().await
        })
        .await
    }

    async fn set_emulator_path(
        &self,
        emulator_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        let emulator_id = emulator_id.to_string();
        let path = path.map(str::to_string);
        self.call(ApiMethod::SetEmulatorPath, move |api| async move {
            api.set_emulator_path(&emulator_id, path.as_deref()).await
        })
        .await
    }

    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        self.call(ApiMethod::GetEmulatorSetup, move |api| async move {
            api.get_emulator_setup().await
        })
        .await
    }

    async fn setup_emulators(&self, ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        let ids = ids.map(<[_]>::to_vec);
        self.call(ApiMethod::SetupEmulators, move |api| async move {
            api.setup_emulators(ids.as_deref()).await
        })
        .await
    }

    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        self.call(ApiMethod::UpdateEmulators, move |api| async move {
            api.update_emulators().await
        })
        .await
    }

    async fn import_esde(&self) -> ApiResult<ImportResult> {
        self.call(ApiMethod::ImportEsde, move |api| async move {
            api.import_esde().await
        })
        .await
    }

    async fn launch_game(
        &self,
        id: &str,
        options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        let id = id.to_string();
        self.call(ApiMethod::LaunchGame, move |api| async move {
            api.launch_game(&id, options).await
        })
        .await
    }

    async fn set_launch_default(
        &self,
        id: &str,
        option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        let id = id.to_string();
        let option_id = option_id.map(str::to_string);
        self.call(ApiMethod::SetLaunchDefault, move |api| async move {
            api.set_launch_default(&id, option_id.as_deref()).await
        })
        .await
    }

    async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame> {
        let id = id.to_string();
        self.call(ApiMethod::FindLaunchPrograms, move |api| async move {
            api.find_launch_programs(&id).await
        })
        .await
    }

    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        self.call(ApiMethod::GetRunningGame, move |api| async move {
            api.get_running_game().await
        })
        .await
    }

    async fn refresh_metadata(
        &self,
        ids: Option<&[String]>,
        options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        let ids = ids.map(<[_]>::to_vec);
        self.call(ApiMethod::RefreshMetadata, move |api| async move {
            api.refresh_metadata(ids.as_deref(), options).await
        })
        .await
    }

    async fn search_metadata(
        &self,
        game_id: &str,
        query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        let game_id = game_id.to_string();
        let query = query.to_string();
        self.call(ApiMethod::SearchMetadata, move |api| async move {
            api.search_metadata(&game_id, &query).await
        })
        .await
    }

    async fn apply_metadata(
        &self,
        game_id: &str,
        candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::ApplyMetadata, move |api| async move {
            api.apply_metadata(&game_id, candidate).await
        })
        .await
    }

    async fn get_achievements(&self, game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::GetAchievements, move |api| async move {
            api.get_achievements(&game_id).await
        })
        .await
    }

    async fn get_steam_screenshots(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::GetSteamScreenshots, move |api| async move {
            api.get_steam_screenshots(&game_id).await
        })
        .await
    }

    async fn refresh_install_size(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::RefreshInstallSize, move |api| async move {
            api.refresh_install_size(&game_id).await
        })
        .await
    }

    async fn refresh_live_players(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::RefreshLivePlayers, move |api| async move {
            api.refresh_live_players(&game_id).await
        })
        .await
    }

    async fn refresh_active_players(&self) -> ApiResult<()> {
        self.call(ApiMethod::RefreshActivePlayers, move |api| async move {
            api.refresh_active_players().await
        })
        .await
    }

    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        self.call(ApiMethod::RefreshHltbTimes, move |api| async move {
            api.refresh_hltb_times().await
        })
        .await
    }

    async fn stop_hltb_times(&self) -> ApiResult<()> {
        self.call(ApiMethod::StopHltbTimes, move |api| async move {
            api.stop_hltb_times().await
        })
        .await
    }

    async fn set_custom_media(
        &self,
        game_id: &str,
        kind: CustomMediaKind,
        file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        let game_id = game_id.to_string();
        let file_path = file_path.map(str::to_string);
        self.call(ApiMethod::SetCustomMedia, move |api| async move {
            api.set_custom_media(&game_id, kind, file_path.as_deref())
                .await
        })
        .await
    }

    async fn get_settings(&self) -> ApiResult<Settings> {
        self.call(ApiMethod::GetSettings, move |api| async move {
            api.get_settings().await
        })
        .await
    }

    async fn update_settings(&self, patch: SettingsPatch) -> ApiResult<Settings> {
        self.call(ApiMethod::UpdateSettings, move |api| async move {
            api.update_settings(patch).await
        })
        .await
    }

    async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        self.call(ApiMethod::TestCredentials, move |api| async move {
            api.test_credentials(service, credentials).await
        })
        .await
    }

    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        self.call(ApiMethod::GetIgdbLoginStatus, move |api| async move {
            api.get_igdb_login_status().await
        })
        .await
    }

    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        self.call(
            ApiMethod::GetRetroAchievementsStatus,
            move |api| async move { api.get_retro_achievements_status().await },
        )
        .await
    }

    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        self.call(ApiMethod::SyncRetroAchievements, move |api| async move {
            api.sync_retro_achievements().await
        })
        .await
    }

    async fn choose_folder(&self, title: Option<&str>) -> ApiResult<Option<String>> {
        let title = title.map(str::to_string);
        self.call(ApiMethod::ChooseFolder, move |api| async move {
            api.choose_folder(title.as_deref()).await
        })
        .await
    }

    async fn choose_file(&self, options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        self.call(ApiMethod::ChooseFile, move |api| async move {
            api.choose_file(options).await
        })
        .await
    }

    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        self.call(ApiMethod::GetSystemStatus, move |api| async move {
            api.get_system_status().await
        })
        .await
    }

    async fn set_volume(&self, level: f64) -> ApiResult<()> {
        self.call(ApiMethod::SetVolume, move |api| async move {
            api.set_volume(level).await
        })
        .await
    }

    async fn set_muted(&self, muted: bool) -> ApiResult<()> {
        self.call(ApiMethod::SetMuted, move |api| async move {
            api.set_muted(muted).await
        })
        .await
    }

    async fn set_brightness(&self, percent: f64) -> ApiResult<()> {
        self.call(ApiMethod::SetBrightness, move |api| async move {
            api.set_brightness(percent).await
        })
        .await
    }

    async fn set_power_mode(&self, mode: PowerMode) -> ApiResult<()> {
        self.call(ApiMethod::SetPowerMode, move |api| async move {
            api.set_power_mode(mode).await
        })
        .await
    }

    async fn power_action(&self, action: PowerAction) -> ApiResult<()> {
        self.call(ApiMethod::PowerAction, move |api| async move {
            api.power_action(action).await
        })
        .await
    }

    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> ApiResult<()> {
        self.call(ApiMethod::OpenWindowsSettings, move |api| async move {
            api.open_windows_settings(page).await
        })
        .await
    }

    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        self.call(ApiMethod::GetPerfSample, move |api| async move {
            api.get_perf_sample().await
        })
        .await
    }

    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        self.call(ApiMethod::GetAppInfo, move |api| async move {
            api.get_app_info().await
        })
        .await
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> ApiResult<()> {
        self.call(ApiMethod::SetFullscreen, move |api| async move {
            api.set_fullscreen(fullscreen).await
        })
        .await
    }

    async fn is_fullscreen(&self) -> ApiResult<bool> {
        self.call(ApiMethod::IsFullscreen, move |api| async move {
            api.is_fullscreen().await
        })
        .await
    }

    async fn open_external(&self, url: &str) -> ApiResult<()> {
        let url = url.to_string();
        self.call(ApiMethod::OpenExternal, move |api| async move {
            api.open_external(&url).await
        })
        .await
    }

    async fn open_web_viewer(&self, kind: SteamLinkKind, app_id: i64) -> ApiResult<WebViewerState> {
        self.call(ApiMethod::OpenWebViewer, move |api| async move {
            api.open_web_viewer(kind, app_id).await
        })
        .await
    }

    async fn close_web_viewer(&self) -> ApiResult<()> {
        self.call(ApiMethod::CloseWebViewer, move |api| async move {
            api.close_web_viewer().await
        })
        .await
    }

    async fn steam_workshop_check(&self, game_id: &str) -> ApiResult<Option<bool>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::SteamWorkshopCheck, move |api| async move {
            api.steam_workshop_check(&game_id).await
        })
        .await
    }

    async fn web_viewer_action(&self, action: WebViewerAction) -> ApiResult<()> {
        self.call(ApiMethod::WebViewerAction, move |api| async move {
            api.web_viewer_action(action).await
        })
        .await
    }

    async fn scroll_web_viewer(&self, delta_y: f64) -> ApiResult<()> {
        self.call(ApiMethod::ScrollWebViewer, move |api| async move {
            api.scroll_web_viewer(delta_y).await
        })
        .await
    }

    async fn set_web_viewer_bounds(&self, bounds: WebViewerBounds) -> ApiResult<()> {
        self.call(ApiMethod::SetWebViewerBounds, move |api| async move {
            api.set_web_viewer_bounds(bounds).await
        })
        .await
    }

    async fn set_web_viewer_visible(&self, visible: bool) -> ApiResult<()> {
        self.call(ApiMethod::SetWebViewerVisible, move |api| async move {
            api.set_web_viewer_visible(visible).await
        })
        .await
    }

    async fn open_path(&self, path: &str) -> ApiResult<()> {
        let path = path.to_string();
        self.call(ApiMethod::OpenPath, move |api| async move {
            api.open_path(&path).await
        })
        .await
    }

    async fn show_item_in_folder(&self, path: &str) -> ApiResult<()> {
        let path = path.to_string();
        self.call(ApiMethod::ShowItemInFolder, move |api| async move {
            api.show_item_in_folder(&path).await
        })
        .await
    }

    async fn open_folders(
        &self,
        paths: &[String],
        options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        let paths = paths.to_vec();
        self.call(ApiMethod::OpenFolders, move |api| async move {
            api.open_folders(&paths, options).await
        })
        .await
    }

    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        self.call(ApiMethod::ShowTouchKeyboard, move |api| async move {
            api.show_touch_keyboard().await
        })
        .await
    }

    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        self.call(ApiMethod::GetUpdateStatus, move |api| async move {
            api.get_update_status().await
        })
        .await
    }

    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        self.call(ApiMethod::CheckForUpdates, move |api| async move {
            api.check_for_updates().await
        })
        .await
    }

    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        self.call(ApiMethod::DownloadUpdate, move |api| async move {
            api.download_update().await
        })
        .await
    }

    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        self.call(ApiMethod::InstallUpdate, move |api| async move {
            api.install_update().await
        })
        .await
    }

    async fn peer_party_status(&self, game_id: &str) -> ApiResult<PeerPartyStatus> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::PeerPartyStatus, move |api| async move {
            api.peer_party_status(&game_id).await
        })
        .await
    }

    async fn play_with_peer_party(
        &self,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::PlayWithPeerParty, move |api| async move {
            api.play_with_peer_party(&game_id, options).await
        })
        .await
    }

    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        self.call(ApiMethod::PeerPartyCompatible, move |api| async move {
            api.peer_party_compatible().await
        })
        .await
    }

    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        self.call(ApiMethod::PeerPartySession, move |api| async move {
            api.peer_party_session().await
        })
        .await
    }

    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        self.call(ApiMethod::PeerPartyOfflineStatus, move |api| async move {
            api.peer_party_offline_status().await
        })
        .await
    }

    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        self.call(ApiMethod::PeerPartyOfflineRefresh, move |api| async move {
            api.peer_party_offline_refresh().await
        })
        .await
    }

    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        self.call(ApiMethod::PeerPartyOverlay, move |api| async move {
            api.peer_party_overlay().await
        })
        .await
    }

    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        self.call(ApiMethod::PeerPartyInvite, move |api| async move {
            api.peer_party_invite().await
        })
        .await
    }

    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        self.call(ApiMethod::GetConvertStatus, move |api| async move {
            api.get_convert_status().await
        })
        .await
    }

    async fn check_convert(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        self.call(ApiMethod::CheckConvert, move |api| async move {
            api.check_convert(request).await
        })
        .await
    }

    async fn choose_convert_paths(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        self.call(ApiMethod::ChooseConvertPaths, move |api| async move {
            api.choose_convert_paths(request).await
        })
        .await
    }

    async fn start_convert(&self, request: ConvertRequest) -> ApiResult<ConvertStatus> {
        self.call(ApiMethod::StartConvert, move |api| async move {
            api.start_convert(request).await
        })
        .await
    }

    async fn stop_convert(&self) -> ApiResult<()> {
        self.call(ApiMethod::StopConvert, move |api| async move {
            api.stop_convert().await
        })
        .await
    }

    async fn open_convert_place(&self, need: ConvertNeed) -> ApiResult<()> {
        self.call(ApiMethod::OpenConvertPlace, move |api| async move {
            api.open_convert_place(need).await
        })
        .await
    }

    async fn get_game_recomps(&self, game_id: &str) -> ApiResult<Option<GameRecomps>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::GetGameRecomps, move |api| async move {
            api.get_game_recomps(&game_id).await
        })
        .await
    }

    async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::SetPreferredRecomp, move |api| async move {
            api.set_preferred_recomp(&game_id, &recomp_id).await
        })
        .await
    }

    async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        let tag = tag.map(str::to_string);
        self.call(ApiMethod::InstallRecomp, move |api| async move {
            api.install_recomp(&recomp_id, tag.as_deref()).await
        })
        .await
    }

    async fn update_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::UpdateRecomp, move |api| async move {
            api.update_recomp(&recomp_id).await
        })
        .await
    }

    async fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        let tag = tag.map(str::to_string);
        self.call(ApiMethod::SetRecompVersion, move |api| async move {
            api.set_recomp_version(&recomp_id, tag.as_deref()).await
        })
        .await
    }

    async fn update_all_recomps(&self) -> ApiResult<()> {
        self.call(ApiMethod::UpdateAllRecomps, move |api| async move {
            api.update_all_recomps().await
        })
        .await
    }

    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        self.call(ApiMethod::CheckRecompUpdates, move |api| async move {
            api.check_recomp_updates().await
        })
        .await
    }

    async fn uninstall_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::UninstallRecomp, move |api| async move {
            api.uninstall_recomp(&recomp_id).await
        })
        .await
    }

    async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        let game_id = game_id.to_string();
        let recomp_id = recomp_id.map(str::to_string);
        self.call(ApiMethod::LaunchRecomp, move |api| async move {
            api.launch_recomp(&game_id, recomp_id.as_deref()).await
        })
        .await
    }

    async fn get_recomp_releases(&self, recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::GetRecompReleases, move |api| async move {
            api.get_recomp_releases(&recomp_id).await
        })
        .await
    }

    async fn get_recomp_readme(&self, recomp_id: &str) -> ApiResult<String> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::GetRecompReadme, move |api| async move {
            api.get_recomp_readme(&recomp_id).await
        })
        .await
    }

    async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        let game_id = game_id.to_string();
        let recomp_id = recomp_id.to_string();
        let need_id = need_id.to_string();
        self.call(ApiMethod::PickRecompGameFile, move |api| async move {
            api.pick_recomp_game_file(&game_id, &recomp_id, &need_id)
                .await
        })
        .await
    }

    async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        let game_id = game_id.to_string();
        let recomp_id = recomp_id.to_string();
        let need_id = need_id.to_string();
        let path = path.map(str::to_string);
        self.call(ApiMethod::SetRecompGameFile, move |api| async move {
            api.set_recomp_game_file(&game_id, &recomp_id, &need_id, path.as_deref())
                .await
        })
        .await
    }

    async fn list_recomp_executables(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::ListRecompExecutables, move |api| async move {
            api.list_recomp_executables(&recomp_id).await
        })
        .await
    }

    async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        let recomp_id = recomp_id.to_string();
        let path = path.map(str::to_string);
        self.call(ApiMethod::SetRecompExecutable, move |api| async move {
            api.set_recomp_executable(&recomp_id, path.as_deref()).await
        })
        .await
    }

    async fn pick_recomp_executable(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::PickRecompExecutable, move |api| async move {
            api.pick_recomp_executable(&recomp_id).await
        })
        .await
    }

    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        self.call(ApiMethod::GetRecompSettings, move |api| async move {
            api.get_recomp_settings().await
        })
        .await
    }

    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        self.call(ApiMethod::BrowseRecomps, move |api| async move {
            api.browse_recomps().await
        })
        .await
    }

    async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::SetRecompFavorite, move |api| async move {
            api.set_recomp_favorite(&recomp_id, favorite).await
        })
        .await
    }

    async fn add_recomp_to_library(&self, recomp_id: &str) -> ApiResult<String> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::AddRecompToLibrary, move |api| async move {
            api.add_recomp_to_library(&recomp_id).await
        })
        .await
    }

    async fn check_recomp_repo(&self, url: &str) -> ApiResult<RecompRepoCheck> {
        let url = url.to_string();
        self.call(ApiMethod::CheckRecompRepo, move |api| async move {
            api.check_recomp_repo(&url).await
        })
        .await
    }

    async fn add_recomp(&self, input: RecompAddInput) -> ApiResult<AddRecompResult> {
        self.call(ApiMethod::AddRecomp, move |api| async move {
            api.add_recomp(input).await
        })
        .await
    }

    async fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::RemoveAddedRecomp, move |api| async move {
            api.remove_added_recomp(&recomp_id, uninstall).await
        })
        .await
    }

    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        self.call(ApiMethod::ReadRecompClipboard, move |api| async move {
            api.read_recomp_clipboard().await
        })
        .await
    }

    async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        let paths = paths.map(<[_]>::to_vec);
        self.call(ApiMethod::ScanRecompImport, move |api| async move {
            api.scan_recomp_import(paths.as_deref()).await
        })
        .await
    }

    async fn import_recomps(&self, items: &[RecompImportRequest]) -> ApiResult<RecompImportResult> {
        let items = items.to_vec();
        self.call(ApiMethod::ImportRecomps, move |api| async move {
            api.import_recomps(&items).await
        })
        .await
    }

    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        self.call(ApiMethod::CancelRecompImport, move |api| async move {
            api.cancel_recomp_import().await
        })
        .await
    }

    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        self.call(ApiMethod::RefreshRecompCatalog, move |api| async move {
            api.refresh_recomp_catalog().await
        })
        .await
    }

    async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::SetRecompAutoUpdate, move |api| async move {
            api.set_recomp_auto_update(&recomp_id, on).await
        })
        .await
    }

    async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        let recomp_id = recomp_id.to_string();
        let paths = paths.map(<[_]>::to_vec);
        self.call(ApiMethod::SetRecompSavePaths, move |api| async move {
            api.set_recomp_save_paths(&recomp_id, paths.as_deref())
                .await
        })
        .await
    }

    async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        let recomp_id = recomp_id.to_string();
        let path = path.map(str::to_string);
        self.call(ApiMethod::AddRecompSaveFolder, move |api| async move {
            api.add_recomp_save_folder(&recomp_id, path.as_deref())
                .await
        })
        .await
    }

    async fn get_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::GetRecompSaves, move |api| async move {
            api.get_recomp_saves(&recomp_id).await
        })
        .await
    }

    async fn find_recomp_save_folders(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::FindRecompSaveFolders, move |api| async move {
            api.find_recomp_save_folders(&recomp_id).await
        })
        .await
    }

    async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::SetRecompCloud, move |api| async move {
            api.set_recomp_cloud(&recomp_id, enabled).await
        })
        .await
    }

    async fn sync_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompCloudState> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::SyncRecompSaves, move |api| async move {
            api.sync_recomp_saves(&recomp_id).await
        })
        .await
    }

    async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::ResolveRecompConflict, move |api| async move {
            api.resolve_recomp_conflict(&recomp_id, keep).await
        })
        .await
    }

    async fn get_pc_saves(&self, game_id: &str) -> ApiResult<Option<PcSaveView>> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::GetPcSaves, move |api| async move {
            api.get_pc_saves(&game_id).await
        })
        .await
    }

    async fn inspect_pc_save_folder(
        &self,
        game_id: &str,
        path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        let game_id = game_id.to_string();
        let path = path.to_string();
        self.call(ApiMethod::InspectPcSaveFolder, move |api| async move {
            api.inspect_pc_save_folder(&game_id, &path).await
        })
        .await
    }

    async fn set_pc_save_folder(&self, game_id: &str, path: Option<&str>) -> ApiResult<PcSaveView> {
        let game_id = game_id.to_string();
        let path = path.map(str::to_string);
        self.call(ApiMethod::SetPcSaveFolder, move |api| async move {
            api.set_pc_save_folder(&game_id, path.as_deref()).await
        })
        .await
    }

    async fn sync_pc_saves(&self, game_id: &str) -> ApiResult<PcSaveView> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::SyncPcSaves, move |api| async move {
            api.sync_pc_saves(&game_id).await
        })
        .await
    }

    async fn resolve_pc_save_conflict(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::ResolvePcSaveConflict, move |api| async move {
            api.resolve_pc_save_conflict(&game_id, keep).await
        })
        .await
    }

    async fn answer_pc_save_copy(&self, game_id: &str, use_: bool) -> ApiResult<PcSaveView> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::AnswerPcSaveCopy, move |api| async move {
            api.answer_pc_save_copy(&game_id, use_).await
        })
        .await
    }

    async fn open_recomp_folder(&self, recomp_id: &str, which: RecompFolderKind) -> ApiResult<()> {
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::OpenRecompFolder, move |api| async move {
            api.open_recomp_folder(&recomp_id, which).await
        })
        .await
    }

    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        self.call(ApiMethod::GetRecompImageOffers, move |api| async move {
            api.get_recomp_image_offers().await
        })
        .await
    }

    async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        let key = key.to_string();
        self.call(ApiMethod::AnswerRecompImageOffer, move |api| async move {
            api.answer_recomp_image_offer(&key, answer).await
        })
        .await
    }

    async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        let game_id = game_id.to_string();
        let recomp_id = recomp_id.to_string();
        self.call(ApiMethod::AskRecompImageDelete, move |api| async move {
            api.ask_recomp_image_delete(&game_id, &recomp_id).await
        })
        .await
    }

    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        self.call(ApiMethod::GetRecompHeldImages, move |api| async move {
            api.get_recomp_held_images().await
        })
        .await
    }

    async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        let hold_id = hold_id.to_string();
        self.call(ApiMethod::AnswerRecompHeldImage, move |api| async move {
            api.answer_recomp_held_image(&hold_id, answer).await
        })
        .await
    }

    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        self.call(ApiMethod::GetVrMods, move |api| async move {
            api.get_vr_mods().await
        })
        .await
    }

    async fn get_vr_mod_releases(&self, mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        let mod_id = mod_id.to_string();
        self.call(ApiMethod::GetVrModReleases, move |api| async move {
            api.get_vr_mod_releases(&mod_id).await
        })
        .await
    }

    async fn get_vr_mod_readme(&self, mod_id: &str) -> ApiResult<String> {
        let mod_id = mod_id.to_string();
        self.call(ApiMethod::GetVrModReadme, move |api| async move {
            api.get_vr_mod_readme(&mod_id).await
        })
        .await
    }

    async fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> ApiResult<()> {
        let mod_id = mod_id.to_string();
        let tag = tag.map(str::to_string);
        self.call(ApiMethod::DownloadVrMod, move |api| async move {
            api.download_vr_mod(&mod_id, tag.as_deref()).await
        })
        .await
    }

    async fn update_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        let mod_id = mod_id.to_string();
        self.call(ApiMethod::UpdateVrMod, move |api| async move {
            api.update_vr_mod(&mod_id).await
        })
        .await
    }

    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        self.call(ApiMethod::CheckVrModUpdates, move |api| async move {
            api.check_vr_mod_updates().await
        })
        .await
    }

    async fn remove_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        let mod_id = mod_id.to_string();
        self.call(ApiMethod::RemoveVrMod, move |api| async move {
            api.remove_vr_mod(&mod_id).await
        })
        .await
    }

    async fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> ApiResult<()> {
        let mod_id = mod_id.map(str::to_string);
        self.call(ApiMethod::OpenVrModFolder, move |api| async move {
            api.open_vr_mod_folder(mod_id.as_deref()).await
        })
        .await
    }

    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        self.call(ApiMethod::GetStreamingStatus, move |api| async move {
            api.get_streaming_status().await
        })
        .await
    }

    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        self.call(ApiMethod::StartStreamingPairing, move |api| async move {
            api.start_streaming_pairing().await
        })
        .await
    }

    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        self.call(ApiMethod::CancelStreamingPairing, move |api| async move {
            api.cancel_streaming_pairing().await
        })
        .await
    }

    async fn remove_streaming_client(&self, client_id: &str) -> ApiResult<StreamingStatus> {
        let client_id = client_id.to_string();
        self.call(ApiMethod::RemoveStreamingClient, move |api| async move {
            api.remove_streaming_client(&client_id).await
        })
        .await
    }

    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        self.call(ApiMethod::FindStreamingHosts, move |api| async move {
            api.find_streaming_hosts().await
        })
        .await
    }

    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        self.call(ApiMethod::FirstStartHosts, move |api| async move {
            api.first_start_hosts().await
        })
        .await
    }

    async fn set_park_hold(&self, hold: bool) -> ApiResult<()> {
        self.call(ApiMethod::SetParkHold, move |api| async move {
            api.set_park_hold(hold).await
        })
        .await
    }

    async fn set_park_resume_state(&self, state: ParkResumeState) -> ApiResult<()> {
        self.call(ApiMethod::SetParkResumeState, move |api| async move {
            api.set_park_resume_state(state).await
        })
        .await
    }

    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        self.call(ApiMethod::TakeParkResumeState, move |api| async move {
            api.take_park_resume_state().await
        })
        .await
    }

    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        self.call(ApiMethod::TakeParkedNotices, move |api| async move {
            api.take_parked_notices().await
        })
        .await
    }

    async fn pair_streaming_host(&self, address: &str, pin: &str) -> ApiResult<PairedHost> {
        let address = address.to_string();
        let pin = pin.to_string();
        self.call(ApiMethod::PairStreamingHost, move |api| async move {
            api.pair_streaming_host(&address, &pin).await
        })
        .await
    }

    async fn remove_streaming_host(&self, host_id: &str) -> ApiResult<StreamingStatus> {
        let host_id = host_id.to_string();
        self.call(ApiMethod::RemoveStreamingHost, move |api| async move {
            api.remove_streaming_host(&host_id).await
        })
        .await
    }

    async fn set_streaming_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        let host_id = host_id.to_string();
        let address = address.map(str::to_string);
        self.call(ApiMethod::SetStreamingHostAddress, move |api| async move {
            api.set_streaming_host_address(&host_id, address.as_deref())
                .await
        })
        .await
    }

    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        self.call(ApiMethod::GetRemoteLibrary, move |api| async move {
            api.get_remote_library().await
        })
        .await
    }

    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        self.call(ApiMethod::RefreshRemoteLibrary, move |api| async move {
            api.refresh_remote_library().await
        })
        .await
    }

    async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> ApiResult<()> {
        let game_id = game_id.to_string();
        let host_id = host_id.map(str::to_string);
        self.call(ApiMethod::StreamGame, move |api| async move {
            api.stream_game(&game_id, host_id.as_deref()).await
        })
        .await
    }

    async fn stop_stream(&self) -> ApiResult<()> {
        self.call(ApiMethod::StopStream, move |api| async move {
            api.stop_stream().await
        })
        .await
    }

    async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::SetRemoteFavorite, move |api| async move {
            api.set_remote_favorite(&game_id, favorite).await
        })
        .await
    }

    async fn download_remote_rom(&self, game_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::DownloadRemoteRom, move |api| async move {
            api.download_remote_rom(&game_id).await
        })
        .await
    }

    async fn cancel_remote_rom_download(&self, game_id: &str) -> ApiResult<()> {
        let game_id = game_id.to_string();
        self.call(ApiMethod::CancelRemoteRomDownload, move |api| async move {
            api.cancel_remote_rom_download(&game_id).await
        })
        .await
    }

    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        self.call(ApiMethod::GetHomeButtonStatus, move |api| async move {
            api.get_home_button_status().await
        })
        .await
    }

    async fn start_combo_capture(&self) -> ApiResult<()> {
        self.call(ApiMethod::StartComboCapture, move |api| async move {
            api.start_combo_capture().await
        })
        .await
    }

    async fn stop_combo_capture(&self) -> ApiResult<()> {
        self.call(ApiMethod::StopComboCapture, move |api| async move {
            api.stop_combo_capture().await
        })
        .await
    }

    async fn open_overlay(&self) -> ApiResult<()> {
        self.call(ApiMethod::OpenOverlay, move |api| async move {
            api.open_overlay().await
        })
        .await
    }

    async fn close_overlay(&self) -> ApiResult<()> {
        self.call(ApiMethod::CloseOverlay, move |api| async move {
            api.close_overlay().await
        })
        .await
    }

    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        self.call(ApiMethod::GetOverlayState, move |api| async move {
            api.get_overlay_state().await
        })
        .await
    }

    async fn show_play_out(&self) -> ApiResult<()> {
        self.call(ApiMethod::ShowPlayOut, move |api| async move {
            api.show_play_out().await
        })
        .await
    }

    async fn quit_running_game(&self) -> ApiResult<bool> {
        self.call(ApiMethod::QuitRunningGame, move |api| async move {
            api.quit_running_game().await
        })
        .await
    }

    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        self.call(ApiMethod::GetPerformanceStatus, move |api| async move {
            api.get_performance_status().await
        })
        .await
    }

    async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        let for_game = for_game.map(|v| v.map(str::to_string));
        self.call(ApiMethod::ApplyPowerProfile, move |api| async move {
            api.apply_power_profile(profile, for_game.as_ref().map(|v| v.as_deref()), options)
                .await
        })
        .await
    }

    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        self.call(ApiMethod::InstallPowerHelper, move |api| async move {
            api.install_power_helper().await
        })
        .await
    }

    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        self.call(ApiMethod::RemovePowerHelper, move |api| async move {
            api.remove_power_helper().await
        })
        .await
    }

    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        self.call(ApiMethod::GetMemoryStatus, move |api| async move {
            api.get_memory_status().await
        })
        .await
    }

    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        self.call(ApiMethod::GetControllerWakeStatus, move |api| async move {
            api.get_controller_wake_status().await
        })
        .await
    }

    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        self.call(ApiMethod::FreeMemoryNow, move |api| async move {
            api.free_memory_now().await
        })
        .await
    }

    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        self.call(ApiMethod::GetDisplayStatus, move |api| async move {
            api.get_display_status().await
        })
        .await
    }

    async fn set_display_mode(&self, mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        self.call(ApiMethod::SetDisplayMode, move |api| async move {
            api.set_display_mode(mode).await
        })
        .await
    }

    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::GetOverlayExtras, move |api| async move {
            api.get_overlay_extras().await
        })
        .await
    }

    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        self.call(ApiMethod::GetLiveStats, move |api| async move {
            api.get_live_stats().await
        })
        .await
    }

    async fn set_frame_limit(&self, fps: u32) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::SetFrameLimit, move |api| async move {
            api.set_frame_limit(fps).await
        })
        .await
    }

    async fn set_frame_limit_sync(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::SetFrameLimitSync, move |api| async move {
            api.set_frame_limit_sync(enabled).await
        })
        .await
    }

    async fn set_perf_overlay_level(
        &self,
        level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::SetPerfOverlayLevel, move |api| async move {
            api.set_perf_overlay_level(level).await
        })
        .await
    }

    async fn set_auto_hdr(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::SetAutoHdr, move |api| async move {
            api.set_auto_hdr(enabled).await
        })
        .await
    }

    async fn set_cpu_boost(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        self.call(ApiMethod::SetCpuBoost, move |api| async move {
            api.set_cpu_boost(enabled).await
        })
        .await
    }

    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        self.call(ApiMethod::GetIntelGraphics, move |api| async move {
            api.get_intel_graphics().await
        })
        .await
    }

    async fn set_endurance_gaming(&self, value: &str) -> ApiResult<IntelGraphicsStatus> {
        let value = value.to_string();
        self.call(ApiMethod::SetEnduranceGaming, move |api| async move {
            api.set_endurance_gaming(&value).await
        })
        .await
    }

    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        self.call(ApiMethod::GetMediaSession, move |api| async move {
            api.get_media_session().await
        })
        .await
    }

    async fn media_control(&self, action: MediaAction) -> ApiResult<Option<MediaSession>> {
        self.call(ApiMethod::MediaControl, move |api| async move {
            api.media_control(action).await
        })
        .await
    }

    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        self.call(ApiMethod::GetMusicLibrary, move |api| async move {
            api.get_music_library().await
        })
        .await
    }

    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        self.call(ApiMethod::ChooseMusicFolder, move |api| async move {
            api.choose_music_folder().await
        })
        .await
    }

    async fn get_steam_friends(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        self.call(ApiMethod::GetSteamFriends, move |api| async move {
            api.get_steam_friends(options).await
        })
        .await
    }

    async fn message_steam_friend(&self, steam_id: &str) -> ApiResult<()> {
        let steam_id = steam_id.to_string();
        self.call(ApiMethod::MessageSteamFriend, move |api| async move {
            api.message_steam_friend(&steam_id).await
        })
        .await
    }
}
