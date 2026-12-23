//! The API of the state modules' tests (`vi.mock('../api/client', ..)` with a few `vi.fn()`s): the methods the stores
//! call are [`Spy`]s the test programs, every other method is an error (the original's objects did not have them at
//! all), and [`TestApi::emit`] plays the core's events. A Rust trait needs every method written out: a method
//! PlayOutApi gains goes here too.

#![allow(dead_code, unused_imports, clippy::too_many_arguments)]

use std::collections::VecDeque;
use std::sync::Arc;

use async_trait::async_trait;
use futures::channel::oneshot;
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

use crate::api_ctx::provide_api;

/// What a [`Spy`] answers to one call.
enum Answer<T> {
    Now(ApiResult<T>),
    /// `new Promise((resolve) => (answer = resolve))`; never answered when the sender is dropped.
    Later(oneshot::Receiver<ApiResult<T>>),
}

type Implementation<A, T> = Box<dyn Fn(&A) -> ApiResult<T> + Send + Sync>;

/// `vi.fn()` standing in for one API method: `A` is what it is called with, `T` what it answers.
pub struct Spy<A, T> {
    name: &'static str,
    calls: Mutex<Vec<A>>,
    once: Mutex<VecDeque<Answer<T>>>,
    always: Mutex<Option<Implementation<A, T>>>,
}

impl<A: Clone, T> Spy<A, T> {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            calls: Mutex::default(),
            once: Mutex::default(),
            always: Mutex::default(),
        }
    }

    /// `spy.mock.calls`.
    pub fn calls(&self) -> Vec<A> {
        self.calls.lock().clone()
    }

    /// `spy.mock.calls.length`.
    pub fn count(&self) -> usize {
        self.calls.lock().len()
    }

    /// `spy.mockResolvedValueOnce(value)`.
    pub fn resolve_once(&self, value: T) {
        self.once.lock().push_back(Answer::Now(Ok(value)));
    }

    /// `spy.mockRejectedValueOnce(new Error(message))`.
    pub fn reject_once(&self, message: &str) {
        self.once
            .lock()
            .push_back(Answer::Now(Err(ApiError::new(message))));
    }

    /// `spy.mockReturnValueOnce(new Promise(..))`: the next call answers when the returned sender does.
    pub fn answer_later(&self) -> oneshot::Sender<ApiResult<T>> {
        let (sender, receiver) = oneshot::channel();
        self.once.lock().push_back(Answer::Later(receiver));
        sender
    }

    /// `spy.mockImplementation(async (..) => ..)`: every call without a "once" answer of its own.
    pub fn always(&self, answer: impl Fn(&A) -> ApiResult<T> + Send + Sync + 'static) {
        *self.always.lock() = Some(Box::new(answer));
    }

    /// The call itself: recorded, then answered.
    async fn call(&self, args: A) -> ApiResult<T> {
        self.calls.lock().push(args.clone());
        let once = self.once.lock().pop_front();
        match once {
            Some(Answer::Now(answer)) => answer,
            Some(Answer::Later(receiver)) => match receiver.await {
                Ok(answer) => answer,
                Err(_) => std::future::pending().await,
            },
            None => match self.always.lock().as_ref() {
                Some(answer) => answer(&args),
                None => not_answered(self.name),
            },
        }
    }
}

pub struct TestApi {
    pub get_install_queue: Spy<(), Vec<InstallQueueEntry>>,
    pub remove_from_install_queue: Spy<String, ()>,
    pub move_in_install_queue: Spy<(String, i32), ()>,
    pub pause_install: Spy<Option<String>, ()>,
    pub resume_install: Spy<Option<String>, ()>,
    pub start_convert: Spy<ConvertRequest, ConvertStatus>,
    pub get_settings: Spy<(), Settings>,
    pub update_settings: Spy<SettingsPatch, Settings>,
    pub update_game: Spy<(String, GameUserPatch), LibraryGame>,
    pub set_remote_favorite: Spy<(String, bool), ()>,
    events: EventHub,
}

impl TestApi {
    /// A new API, given to the current window.
    pub fn provide() -> Arc<Self> {
        let api = Arc::new(Self {
            get_install_queue: Spy::new("get_install_queue"),
            remove_from_install_queue: Spy::new("remove_from_install_queue"),
            move_in_install_queue: Spy::new("move_in_install_queue"),
            pause_install: Spy::new("pause_install"),
            resume_install: Spy::new("resume_install"),
            start_convert: Spy::new("start_convert"),
            get_settings: Spy::new("get_settings"),
            update_settings: Spy::new("update_settings"),
            update_game: Spy::new("update_game"),
            set_remote_favorite: Spy::new("set_remote_favorite"),
            events: EventHub::new(),
        });
        provide_api(api.clone());
        api
    }

    /// Play one of the core's events; the window's listeners have run when it returns.
    pub fn emit(&self, event: PlayOutEvent) {
        self.events.emit(&event);
    }

    /// The events, for an answer that plays one before it is given.
    pub fn events(&self) -> EventHub {
        self.events.clone()
    }
}

fn not_answered<T>(method: &str) -> ApiResult<T> {
    Err(ApiError::new(format!(
        "{method} is not answered by the test API"
    )))
}

#[async_trait]
impl PlayOutApi for TestApi {
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        not_answered("get_library")
    }

    async fn get_game(&self, _id: &str) -> ApiResult<Option<LibraryGame>> {
        not_answered("get_game")
    }

    async fn get_game_details(&self, _id: &str) -> ApiResult<Option<GameDetails>> {
        not_answered("get_game_details")
    }

    async fn update_game(&self, id: &str, patch: GameUserPatch) -> ApiResult<LibraryGame> {
        self.update_game.call((id.to_string(), patch)).await
    }

    async fn get_metadata_layers(&self, _id: &str) -> ApiResult<MetadataLayers> {
        not_answered("get_metadata_layers")
    }

    async fn set_metadata_edit(
        &self,
        _id: &str,
        _edit: MetadataEdit,
        _clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        not_answered("set_metadata_edit")
    }

    async fn clear_metadata_edit(
        &self,
        _id: &str,
        _fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        not_answered("clear_metadata_edit")
    }

    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        not_answered("get_metadata_cloud_status")
    }

    async fn set_metadata_cloud_config(
        &self,
        _patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        not_answered("set_metadata_cloud_config")
    }

    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        not_answered("check_metadata_cloud_token")
    }

    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        not_answered("sync_metadata_cloud")
    }

    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        not_answered("list_metadata_suggestions")
    }

    async fn resolve_metadata_suggestion(
        &self,
        _number: i64,
        _action: MetadataSuggestionAction,
        _head_sha: &str,
    ) -> ApiResult<()> {
        not_answered("resolve_metadata_suggestion")
    }

    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        not_answered("share_metadata_relay_url")
    }

    async fn remove_game(&self, _id: &str) -> ApiResult<()> {
        not_answered("remove_game")
    }

    async fn get_local_delete_plan(&self, _id: &str) -> ApiResult<LocalDeletePlan> {
        not_answered("get_local_delete_plan")
    }

    async fn delete_game_locally(
        &self,
        _id: &str,
        _options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        not_answered("delete_game_locally")
    }

    async fn update_ps3_game(&self, _game_id: &str) -> ApiResult<Ps3UpdateResult> {
        not_answered("update_ps3_game")
    }

    async fn get_sessions(&self, _game_id: &str) -> ApiResult<Vec<PlaySession>> {
        not_answered("get_sessions")
    }

    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        not_answered("get_sources")
    }

    async fn scan_sources(&self, _ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        not_answered("scan_sources")
    }

    async fn generate_folders(
        &self,
        _kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        not_answered("generate_folders")
    }

    async fn plan_emulation_move(
        &self,
        _request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        not_answered("plan_emulation_move")
    }

    async fn start_emulation_move(
        &self,
        _to: &str,
        _mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        not_answered("start_emulation_move")
    }

    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        not_answered("cancel_emulation_move")
    }

    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        not_answered("get_emulation_folder_offer")
    }

    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        not_answered("answer_emulation_folder_offer")
    }

    async fn add_manual_game(&self, _input: AddManualGameInput) -> ApiResult<LibraryGame> {
        not_answered("add_manual_game")
    }

    async fn add_games_from_folder(&self, _folder: &str) -> ApiResult<Vec<LibraryGame>> {
        not_answered("add_games_from_folder")
    }

    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        not_answered("get_accounts")
    }

    async fn sign_in(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        not_answered("sign_in")
    }

    async fn sign_out(&self, _source: StoreSourceId) -> ApiResult<AccountStatus> {
        not_answered("sign_out")
    }

    async fn import_owned(
        &self,
        _sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        not_answered("import_owned")
    }

    async fn install_game(&self, _id: &str) -> ApiResult<InstallResult> {
        not_answered("install_game")
    }

    async fn steam_dlc(&self, _game_id: &str) -> ApiResult<SteamDlcInfo> {
        not_answered("steam_dlc")
    }

    async fn set_steam_dlc(&self, _game_id: &str, _disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        not_answered("set_steam_dlc")
    }

    async fn open_steam_dlc_page(&self, _game_id: &str) -> ApiResult<()> {
        not_answered("open_steam_dlc_page")
    }

    async fn upgrade_status(&self, _game_id: &str) -> ApiResult<UpgradeStatus> {
        not_answered("upgrade_status")
    }

    async fn run_upgrade(
        &self,
        _game_id: &str,
        _action: UpgradeAction,
    ) -> ApiResult<UpgradeStatus> {
        not_answered("run_upgrade")
    }

    async fn cancel_upgrade(&self, _game_id: &str) -> ApiResult<()> {
        not_answered("cancel_upgrade")
    }

    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        not_answered("get_storage_drives")
    }

    async fn cancel_install_tracking(&self, _id: &str) -> ApiResult<()> {
        not_answered("cancel_install_tracking")
    }

    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        not_answered("get_installs")
    }

    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        self.get_install_queue.call(()).await
    }

    async fn remove_from_install_queue(&self, game_id: &str) -> ApiResult<()> {
        self.remove_from_install_queue
            .call(game_id.to_string())
            .await
    }

    async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()> {
        self.move_in_install_queue
            .call((game_id.to_string(), delta))
            .await
    }

    async fn pause_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        self.pause_install.call(game_id.map(str::to_string)).await
    }

    async fn resume_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        self.resume_install.call(game_id.map(str::to_string)).await
    }

    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        not_answered("get_systems")
    }

    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        not_answered("get_emulators")
    }

    async fn set_emulator_path(
        &self,
        _emulator_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        not_answered("set_emulator_path")
    }

    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        not_answered("get_emulator_setup")
    }

    async fn setup_emulators(&self, _ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        not_answered("setup_emulators")
    }

    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        not_answered("update_emulators")
    }

    async fn import_esde(&self) -> ApiResult<ImportResult> {
        not_answered("import_esde")
    }

    async fn launch_game(
        &self,
        _id: &str,
        _options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        not_answered("launch_game")
    }

    async fn set_launch_default(
        &self,
        _id: &str,
        _option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        not_answered("set_launch_default")
    }

    async fn find_launch_programs(&self, _id: &str) -> ApiResult<LibraryGame> {
        not_answered("find_launch_programs")
    }

    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        not_answered("get_running_game")
    }

    async fn refresh_metadata(
        &self,
        _ids: Option<&[String]>,
        _options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        not_answered("refresh_metadata")
    }

    async fn search_metadata(
        &self,
        _game_id: &str,
        _query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        not_answered("search_metadata")
    }

    async fn apply_metadata(
        &self,
        _game_id: &str,
        _candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        not_answered("apply_metadata")
    }

    async fn get_achievements(&self, _game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        not_answered("get_achievements")
    }

    async fn get_steam_screenshots(
        &self,
        _game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        not_answered("get_steam_screenshots")
    }

    async fn refresh_install_size(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        not_answered("refresh_install_size")
    }

    async fn refresh_live_players(&self, _game_id: &str) -> ApiResult<Option<LibraryGame>> {
        not_answered("refresh_live_players")
    }

    async fn refresh_active_players(&self) -> ApiResult<()> {
        not_answered("refresh_active_players")
    }

    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        not_answered("refresh_hltb_times")
    }

    async fn stop_hltb_times(&self) -> ApiResult<()> {
        not_answered("stop_hltb_times")
    }

    async fn set_custom_media(
        &self,
        _game_id: &str,
        _kind: CustomMediaKind,
        _file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        not_answered("set_custom_media")
    }

    async fn get_settings(&self) -> ApiResult<Settings> {
        self.get_settings.call(()).await
    }

    async fn update_settings(&self, patch: SettingsPatch) -> ApiResult<Settings> {
        self.update_settings.call(patch).await
    }

    async fn test_credentials(
        &self,
        _service: CredentialService,
        _credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        not_answered("test_credentials")
    }

    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        not_answered("get_igdb_login_status")
    }

    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        not_answered("get_retro_achievements_status")
    }

    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        not_answered("sync_retro_achievements")
    }

    async fn choose_folder(&self, _title: Option<&str>) -> ApiResult<Option<String>> {
        not_answered("choose_folder")
    }

    async fn choose_file(&self, _options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        not_answered("choose_file")
    }

    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        not_answered("get_system_status")
    }

    async fn set_volume(&self, _level: f64) -> ApiResult<()> {
        not_answered("set_volume")
    }

    async fn set_muted(&self, _muted: bool) -> ApiResult<()> {
        not_answered("set_muted")
    }

    async fn set_brightness(&self, _percent: f64) -> ApiResult<()> {
        not_answered("set_brightness")
    }

    async fn set_power_mode(&self, _mode: PowerMode) -> ApiResult<()> {
        not_answered("set_power_mode")
    }

    async fn power_action(&self, _action: PowerAction) -> ApiResult<()> {
        not_answered("power_action")
    }

    async fn open_windows_settings(&self, _page: WindowsSettingsPage) -> ApiResult<()> {
        not_answered("open_windows_settings")
    }

    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        not_answered("get_perf_sample")
    }

    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        not_answered("get_app_info")
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> ApiResult<()> {
        not_answered("set_fullscreen")
    }

    async fn is_fullscreen(&self) -> ApiResult<bool> {
        not_answered("is_fullscreen")
    }

    async fn open_external(&self, _url: &str) -> ApiResult<()> {
        not_answered("open_external")
    }

    async fn open_web_viewer(
        &self,
        _kind: SteamLinkKind,
        _app_id: i64,
    ) -> ApiResult<WebViewerState> {
        not_answered("open_web_viewer")
    }

    async fn close_web_viewer(&self) -> ApiResult<()> {
        not_answered("close_web_viewer")
    }

    async fn steam_workshop_check(&self, _game_id: &str) -> ApiResult<Option<bool>> {
        not_answered("steam_workshop_check")
    }

    async fn web_viewer_action(&self, _action: WebViewerAction) -> ApiResult<()> {
        not_answered("web_viewer_action")
    }

    async fn scroll_web_viewer(&self, _delta_y: f64) -> ApiResult<()> {
        not_answered("scroll_web_viewer")
    }

    async fn set_web_viewer_bounds(&self, _bounds: WebViewerBounds) -> ApiResult<()> {
        not_answered("set_web_viewer_bounds")
    }

    async fn set_web_viewer_visible(&self, _visible: bool) -> ApiResult<()> {
        not_answered("set_web_viewer_visible")
    }

    async fn open_path(&self, _path: &str) -> ApiResult<()> {
        not_answered("open_path")
    }

    async fn show_item_in_folder(&self, _path: &str) -> ApiResult<()> {
        not_answered("show_item_in_folder")
    }

    async fn open_folders(
        &self,
        _paths: &[String],
        _options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        not_answered("open_folders")
    }

    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        not_answered("show_touch_keyboard")
    }

    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        not_answered("get_update_status")
    }

    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        not_answered("check_for_updates")
    }

    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        not_answered("download_update")
    }

    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        not_answered("install_update")
    }

    async fn peer_party_status(&self, _game_id: &str) -> ApiResult<PeerPartyStatus> {
        not_answered("peer_party_status")
    }

    async fn play_with_peer_party(
        &self,
        _game_id: &str,
        _options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        not_answered("play_with_peer_party")
    }

    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        not_answered("peer_party_compatible")
    }

    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        not_answered("peer_party_session")
    }

    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        not_answered("peer_party_offline_status")
    }

    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        not_answered("peer_party_offline_refresh")
    }

    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        not_answered("peer_party_overlay")
    }

    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        not_answered("peer_party_invite")
    }

    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        not_answered("get_convert_status")
    }

    async fn check_convert(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        not_answered("check_convert")
    }

    async fn choose_convert_paths(
        &self,
        _request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        not_answered("choose_convert_paths")
    }

    async fn start_convert(&self, request: ConvertRequest) -> ApiResult<ConvertStatus> {
        self.start_convert.call(request).await
    }

    async fn stop_convert(&self) -> ApiResult<()> {
        not_answered("stop_convert")
    }

    async fn open_convert_place(&self, _need: ConvertNeed) -> ApiResult<()> {
        not_answered("open_convert_place")
    }

    async fn get_game_recomps(&self, _game_id: &str) -> ApiResult<Option<GameRecomps>> {
        not_answered("get_game_recomps")
    }

    async fn set_preferred_recomp(&self, _game_id: &str, _recomp_id: &str) -> ApiResult<()> {
        not_answered("set_preferred_recomp")
    }

    async fn install_recomp(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        not_answered("install_recomp")
    }

    async fn update_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        not_answered("update_recomp")
    }

    async fn set_recomp_version(&self, _recomp_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        not_answered("set_recomp_version")
    }

    async fn update_all_recomps(&self) -> ApiResult<()> {
        not_answered("update_all_recomps")
    }

    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        not_answered("check_recomp_updates")
    }

    async fn uninstall_recomp(&self, _recomp_id: &str) -> ApiResult<()> {
        not_answered("uninstall_recomp")
    }

    async fn launch_recomp(
        &self,
        _game_id: &str,
        _recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        not_answered("launch_recomp")
    }

    async fn get_recomp_releases(&self, _recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        not_answered("get_recomp_releases")
    }

    async fn get_recomp_readme(&self, _recomp_id: &str) -> ApiResult<String> {
        not_answered("get_recomp_readme")
    }

    async fn pick_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        not_answered("pick_recomp_game_file")
    }

    async fn set_recomp_game_file(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _need_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        not_answered("set_recomp_game_file")
    }

    async fn list_recomp_executables(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        not_answered("list_recomp_executables")
    }

    async fn set_recomp_executable(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        not_answered("set_recomp_executable")
    }

    async fn pick_recomp_executable(&self, _recomp_id: &str) -> ApiResult<RecompExecutables> {
        not_answered("pick_recomp_executable")
    }

    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        not_answered("get_recomp_settings")
    }

    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        not_answered("browse_recomps")
    }

    async fn set_recomp_favorite(&self, _recomp_id: &str, _favorite: bool) -> ApiResult<()> {
        not_answered("set_recomp_favorite")
    }

    async fn add_recomp_to_library(&self, _recomp_id: &str) -> ApiResult<String> {
        not_answered("add_recomp_to_library")
    }

    async fn check_recomp_repo(&self, _url: &str) -> ApiResult<RecompRepoCheck> {
        not_answered("check_recomp_repo")
    }

    async fn add_recomp(&self, _input: RecompAddInput) -> ApiResult<AddRecompResult> {
        not_answered("add_recomp")
    }

    async fn remove_added_recomp(&self, _recomp_id: &str, _uninstall: bool) -> ApiResult<()> {
        not_answered("remove_added_recomp")
    }

    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        not_answered("read_recomp_clipboard")
    }

    async fn scan_recomp_import(
        &self,
        _paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        not_answered("scan_recomp_import")
    }

    async fn import_recomps(
        &self,
        _items: &[RecompImportRequest],
    ) -> ApiResult<RecompImportResult> {
        not_answered("import_recomps")
    }

    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        not_answered("cancel_recomp_import")
    }

    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        not_answered("refresh_recomp_catalog")
    }

    async fn set_recomp_auto_update(&self, _recomp_id: &str, _on: bool) -> ApiResult<()> {
        not_answered("set_recomp_auto_update")
    }

    async fn set_recomp_save_paths(
        &self,
        _recomp_id: &str,
        _paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        not_answered("set_recomp_save_paths")
    }

    async fn add_recomp_save_folder(
        &self,
        _recomp_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        not_answered("add_recomp_save_folder")
    }

    async fn get_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        not_answered("get_recomp_saves")
    }

    async fn find_recomp_save_folders(&self, _recomp_id: &str) -> ApiResult<RecompSaves> {
        not_answered("find_recomp_save_folders")
    }

    async fn set_recomp_cloud(&self, _recomp_id: &str, _enabled: bool) -> ApiResult<()> {
        not_answered("set_recomp_cloud")
    }

    async fn sync_recomp_saves(&self, _recomp_id: &str) -> ApiResult<RecompCloudState> {
        not_answered("sync_recomp_saves")
    }

    async fn resolve_recomp_conflict(
        &self,
        _recomp_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        not_answered("resolve_recomp_conflict")
    }

    async fn get_pc_saves(&self, _game_id: &str) -> ApiResult<Option<PcSaveView>> {
        not_answered("get_pc_saves")
    }

    async fn inspect_pc_save_folder(
        &self,
        _game_id: &str,
        _path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        not_answered("inspect_pc_save_folder")
    }

    async fn set_pc_save_folder(
        &self,
        _game_id: &str,
        _path: Option<&str>,
    ) -> ApiResult<PcSaveView> {
        not_answered("set_pc_save_folder")
    }

    async fn sync_pc_saves(&self, _game_id: &str) -> ApiResult<PcSaveView> {
        not_answered("sync_pc_saves")
    }

    async fn resolve_pc_save_conflict(
        &self,
        _game_id: &str,
        _keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        not_answered("resolve_pc_save_conflict")
    }

    async fn answer_pc_save_copy(&self, _game_id: &str, _use_: bool) -> ApiResult<PcSaveView> {
        not_answered("answer_pc_save_copy")
    }

    async fn open_recomp_folder(
        &self,
        _recomp_id: &str,
        _which: RecompFolderKind,
    ) -> ApiResult<()> {
        not_answered("open_recomp_folder")
    }

    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        not_answered("get_recomp_image_offers")
    }

    async fn answer_recomp_image_offer(
        &self,
        _key: &str,
        _answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        not_answered("answer_recomp_image_offer")
    }

    async fn ask_recomp_image_delete(
        &self,
        _game_id: &str,
        _recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        not_answered("ask_recomp_image_delete")
    }

    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        not_answered("get_recomp_held_images")
    }

    async fn answer_recomp_held_image(
        &self,
        _hold_id: &str,
        _answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        not_answered("answer_recomp_held_image")
    }

    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        not_answered("get_vr_mods")
    }

    async fn get_vr_mod_releases(&self, _mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        not_answered("get_vr_mod_releases")
    }

    async fn get_vr_mod_readme(&self, _mod_id: &str) -> ApiResult<String> {
        not_answered("get_vr_mod_readme")
    }

    async fn download_vr_mod(&self, _mod_id: &str, _tag: Option<&str>) -> ApiResult<()> {
        not_answered("download_vr_mod")
    }

    async fn update_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        not_answered("update_vr_mod")
    }

    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        not_answered("check_vr_mod_updates")
    }

    async fn remove_vr_mod(&self, _mod_id: &str) -> ApiResult<()> {
        not_answered("remove_vr_mod")
    }

    async fn open_vr_mod_folder(&self, _mod_id: Option<&str>) -> ApiResult<()> {
        not_answered("open_vr_mod_folder")
    }

    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        not_answered("get_streaming_status")
    }

    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        not_answered("start_streaming_pairing")
    }

    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        not_answered("cancel_streaming_pairing")
    }

    async fn remove_streaming_client(&self, _client_id: &str) -> ApiResult<StreamingStatus> {
        not_answered("remove_streaming_client")
    }

    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        not_answered("find_streaming_hosts")
    }

    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        not_answered("first_start_hosts")
    }

    async fn set_park_hold(&self, _hold: bool) -> ApiResult<()> {
        not_answered("set_park_hold")
    }

    async fn set_park_resume_state(&self, _state: ParkResumeState) -> ApiResult<()> {
        not_answered("set_park_resume_state")
    }

    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        not_answered("take_park_resume_state")
    }

    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        not_answered("take_parked_notices")
    }

    async fn pair_streaming_host(&self, _address: &str, _pin: &str) -> ApiResult<PairedHost> {
        not_answered("pair_streaming_host")
    }

    async fn remove_streaming_host(&self, _host_id: &str) -> ApiResult<StreamingStatus> {
        not_answered("remove_streaming_host")
    }

    async fn set_streaming_host_address(
        &self,
        _host_id: &str,
        _address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        not_answered("set_streaming_host_address")
    }

    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        not_answered("get_remote_library")
    }

    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        not_answered("refresh_remote_library")
    }

    async fn stream_game(&self, _game_id: &str, _host_id: Option<&str>) -> ApiResult<()> {
        not_answered("stream_game")
    }

    async fn stop_stream(&self) -> ApiResult<()> {
        not_answered("stop_stream")
    }

    async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()> {
        self.set_remote_favorite
            .call((game_id.to_string(), favorite))
            .await
    }

    async fn download_remote_rom(&self, _game_id: &str) -> ApiResult<()> {
        not_answered("download_remote_rom")
    }

    async fn cancel_remote_rom_download(&self, _game_id: &str) -> ApiResult<()> {
        not_answered("cancel_remote_rom_download")
    }

    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        not_answered("get_home_button_status")
    }

    async fn start_combo_capture(&self) -> ApiResult<()> {
        not_answered("start_combo_capture")
    }

    async fn stop_combo_capture(&self) -> ApiResult<()> {
        not_answered("stop_combo_capture")
    }

    async fn open_overlay(&self) -> ApiResult<()> {
        not_answered("open_overlay")
    }

    async fn close_overlay(&self) -> ApiResult<()> {
        not_answered("close_overlay")
    }

    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        not_answered("get_overlay_state")
    }

    async fn show_play_out(&self) -> ApiResult<()> {
        not_answered("show_play_out")
    }

    async fn quit_running_game(&self) -> ApiResult<bool> {
        not_answered("quit_running_game")
    }

    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        not_answered("get_performance_status")
    }

    async fn apply_power_profile(
        &self,
        _profile: ApplyPowerProfileChoice,
        _for_game: Option<Option<&str>>,
        _options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        not_answered("apply_power_profile")
    }

    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        not_answered("install_power_helper")
    }

    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        not_answered("remove_power_helper")
    }

    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        not_answered("get_memory_status")
    }

    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        not_answered("get_controller_wake_status")
    }

    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        not_answered("free_memory_now")
    }

    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        not_answered("get_display_status")
    }

    async fn set_display_mode(&self, _mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        not_answered("set_display_mode")
    }

    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        not_answered("get_overlay_extras")
    }

    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        not_answered("get_live_stats")
    }

    async fn set_frame_limit(&self, _fps: u32) -> ApiResult<OverlayExtrasStatus> {
        not_answered("set_frame_limit")
    }

    async fn set_frame_limit_sync(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        not_answered("set_frame_limit_sync")
    }

    async fn set_perf_overlay_level(
        &self,
        _level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        not_answered("set_perf_overlay_level")
    }

    async fn set_auto_hdr(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        not_answered("set_auto_hdr")
    }

    async fn set_cpu_boost(&self, _enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        not_answered("set_cpu_boost")
    }

    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        not_answered("get_intel_graphics")
    }

    async fn set_endurance_gaming(&self, _value: &str) -> ApiResult<IntelGraphicsStatus> {
        not_answered("set_endurance_gaming")
    }

    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        not_answered("get_media_session")
    }

    async fn media_control(&self, _action: MediaAction) -> ApiResult<Option<MediaSession>> {
        not_answered("media_control")
    }

    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        not_answered("get_music_library")
    }

    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        not_answered("choose_music_folder")
    }

    async fn get_steam_friends(
        &self,
        _options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        not_answered("get_steam_friends")
    }

    async fn message_steam_friend(&self, _steam_id: &str) -> ApiResult<()> {
        not_answered("message_steam_friend")
    }

    fn on(&self, listener: EventListener) -> Unsubscribe {
        self.events.subscribe(listener)
    }
}
