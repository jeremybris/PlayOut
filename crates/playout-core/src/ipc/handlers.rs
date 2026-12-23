// The main-process implementation of every PlayOutApi method (port of src/main/ipc/handlers.ts).
//
// `create_handlers(services)` gives the API the UI calls. Every argument that came from a screen is checked here
// before a service sees it (the zod schemas of the original; see handlers/schemas.rs for what is left of them with
// a typed API), and every game sent to the screens goes through shared/library_game.

mod adapters;
mod schemas;
mod seams;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use chrono::{SecondsFormat, TimeZone, Utc};
use futures::future::BoxFuture;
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
    convert_pair, direction_formats, ConvertDirectionRequest, ConvertMissing, ConvertNeed,
    ConvertRequest, ConvertStatus,
};
use playout_shared::emulation_move::{
    EmulationFolderOffer, EmulationMoveMode, EmulationMovePlan, EmulationMoveRequest,
    EmulationMoveResult,
};
use playout_shared::friends::{SteamFriendsStatus, STEAM_ID64};
use playout_shared::i18n::Translate;
use playout_shared::launch_options::play_choices;
use playout_shared::library_game::{
    game_details, library_game, library_games, screen_remote_library, screen_snapshot,
};
use playout_shared::memory::MemoryStatus;
use playout_shared::metadata_cloud::{
    MetadataCloudConfigPatch, MetadataCloudStatus, MetadataSuggestion,
};
use playout_shared::metadata_edit::{MetadataEdit, MetadataEditField, MetadataLayers};
use playout_shared::overlay::{
    DisplayMode, DisplayStatus, HomeButtonStatus, MediaAction, MediaSession, MusicLibrary,
    OverlayState, PerformanceStatus, DYNAMIC_FPS,
};
use playout_shared::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel, FRAME_LIMIT_MAX,
};
use playout_shared::parked_notices::ParkedNotice;
use playout_shared::pc_saves::{PcSaveFolderCheck, PcSaveView};
use playout_shared::peerparty::{
    OfflineModeStatus, OfflinePlayOutcome, PeerPartyCompatible, PeerPartyInviteResult,
    PeerPartyMode, PeerPartyOverlayStatus, PeerPartyPlayOptions, PeerPartySession, PeerPartyStatus,
};
use playout_shared::recomp::{
    GameFileState, GameRecomps, RecompAddInput, RecompBrowseView, RecompCatalogStatus,
    RecompCloudState, RecompExecutables, RecompHeldAnswer, RecompHeldImage, RecompImageOffer,
    RecompImportRequest, RecompImportResult, RecompImportScan, RecompLaunchFailure,
    RecompLaunchResult, RecompRelease, RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use playout_shared::recomp_play::{recomp_in_place_of, recomp_only_key, recomp_to_play};
use playout_shared::translate_vars;
use playout_shared::types::{
    AccountStatus, AchievementsInfo, AppInfo, CredentialCheck, CredentialService, DiscoveredHost,
    EmulatorSetupStatus, EmulatorStatus, GameDetails, GameUserDataPatch, GameUserPatch,
    IgdbLoginStatus, ImportOwnedResult, ImportResult, InstallProgress, InstallQueueEntry,
    InstallResult, LaunchError, LaunchErrorKind, LaunchErrorPayload, LaunchResult, LaunchSpec,
    LibraryGame, LibrarySettingsPatch, LocalDeleteOptions, LocalDeletePlan, LocalDeleteResult,
    MediaKind, MetadataCandidate, PairedHost, ParkResumeModal, ParkResumeState,
    PeerpartyOfflineNoticePayload, PerfSample, PlayOutEvent, PlaySession, PowerAction, PowerMode,
    Ps3UpdateResult, RetroAchievementsStatus, ScanResult, ScreenLibrarySnapshot,
    ScreenRemoteLibrary, ServiceCredentials, Settings, SettingsPatch, SourceId, SourceStatus,
    SteamDlcInfo, SteamDlcResult, SteamScreenshot, StorageDrive, StoreSourceId, StreamingStatus,
    SystemInfo, SystemSettingsPatch, SystemStatus, UpdateStatus, WindowsSettingsPage,
};
use playout_shared::upgrades::{upgrade_running_message, UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};
use regex::Regex;

use crate::achievements::achievements_service::RemoteRomRead;
use crate::emulation::generated_folders::{
    generate_folders, generated_folder_path, GeneratedFolderKind,
};
use crate::events::EventBus;
use crate::host::{
    host, BrowserWindow, FileFilter as HostFileFilter, LoginItemSettings, OpenDialogOptions,
    OpenDialogProperty, PathName,
};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::open_dialogs::show_open_dialog;
use crate::store::settings_schema::{parse_settings_patch, CREDENTIAL_SCHEMAS};
use crate::util::paths::login_item_path;

use self::schemas::{
    address_schema, at_most, id_schema, int_between, js_trim, number_between, option_id_schema,
    path_schema, pin_schema, recomp_id_schema, recomp_need_schema, recomp_tag_schema,
    stream_id_schema, string_between, vr_mod_id_schema,
};

pub use self::schemas::{parse_user_launch, parse_user_patch};
pub use self::seams::{
    AccountsApi, AchievementsApi, ControllerWakeApi, ConvertApi, EmulationApi, EmulationMoveApi,
    EmulatorSetupApi, EnqueueRequest, FriendsApi, ImageCacheApi, InstallSizesApi, InstallsApi,
    IntoSeam, LauncherApi, LibraryApi, LocalDeleteApi, MergedLocalMedia, MergedScan, MetadataApi,
    MetadataCloudApi, OverlayApi, PcSavesApi, PeerPartyApi, PeerPartyOverlayApi, ProvidersApi,
    Ps3UpdatesApi, RatingsApi, RecompApi, ScanApi, SettingsApi, SteamDlcApi, SteamScreenshotsApi,
    SteamTagsApi, StreamingApi, SystemApi, UpdatesApi, UpgradesApi, VrModsApi, WebViewerApi,
    WindowApi,
};

/// Re-exported as in the original (`export type { Game }`).
pub use playout_shared::types::Game;

/// The main window's page parking (main/window-park.ts): the renderer's hold, its resume state and the notices kept
/// while parked.
#[derive(Clone)]
pub struct AppServicesWindowPark {
    pub set_hold: Arc<dyn Fn(bool) + Send + Sync>,
    pub set_resume_state: Arc<dyn Fn(ParkResumeState) + Send + Sync>,
    pub take_resume_state: Arc<dyn Fn() -> Option<ParkResumeState> + Send + Sync>,
    pub take_notices: Arc<dyn Fn() -> Vec<ParkedNotice> + Send + Sync>,
}

/// Everything the handlers call. Each service is the part of it the handlers use (handlers/seams.rs): the real
/// services implement those traits, so `Arc<TheService>` goes straight into its field.
#[derive(Clone)]
pub struct AppServices {
    /// Moving the Emulation folder (Settings › Library), and where it may be.
    pub emulation_move: Option<Arc<dyn EmulationMoveApi>>,
    pub settings: Arc<dyn SettingsApi>,
    pub library: Arc<dyn LibraryApi>,
    pub providers: Arc<dyn ProvidersApi>,
    pub scan: Arc<dyn ScanApi>,
    pub emulation: Arc<dyn EmulationApi>,
    pub emulator_setup: Arc<dyn EmulatorSetupApi>,
    pub launcher: Arc<dyn LauncherApi>,
    pub metadata: Arc<dyn MetadataApi>,
    pub image_cache: Arc<dyn ImageCacheApi>,
    pub steam_screenshots: Arc<dyn SteamScreenshotsApi>,
    pub system: Arc<dyn SystemApi>,
    pub accounts: Arc<dyn AccountsApi>,
    pub achievements: Arc<dyn AchievementsApi>,
    pub install_sizes: Arc<dyn InstallSizesApi>,
    pub installs: Arc<dyn InstallsApi>,
    pub updates: Arc<dyn UpdatesApi>,
    /// PeerParty: LAN play for eligible installed games, and the overlay's PeerParty tile (main/peerparty).
    pub peer_party: Arc<dyn PeerPartyApi>,
    /// The overlay's PeerParty tab: LAN status, players and the LAN invite (main/peerparty/overlay.ts).
    pub peer_party_overlay: Arc<dyn PeerPartyOverlayApi>,
    pub convert: Arc<dyn ConvertApi>,
    /// Recompilations: the UP button, the Recompilation page, Settings › Recompilations (main/recomp/service.ts).
    pub recomp: Arc<dyn RecompApi>,
    /// PC Saves: the save folders of games the user added, copied to the Emulation folder (main/pc-saves).
    pub pc_saves: Arc<dyn PcSavesApi>,
    /// VR mods: Settings › VR and its browser (main/vr-mods/service.ts).
    pub vr_mods: Arc<dyn VrModsApi>,
    pub streaming: Arc<dyn StreamingApi>,
    /// "Delete from this PC" (services/local-delete.ts).
    pub local_delete: Arc<dyn LocalDeleteApi>,
    /// Steam DLC: the install-time picker and Manage DLC (main/steam-dlc/service.ts).
    pub steam_dlc: Arc<dyn SteamDlcApi>,
    /// The game page's Upgrade menu (main/upgrades/service.ts).
    pub upgrades: Arc<dyn UpgradesApi>,
    /// Settings › Storage: the fixed drives' size and free space (main system/drives.ts).
    pub storage_drives: Arc<dyn Fn() -> BoxFuture<'static, Vec<StorageDrive>> + Send + Sync>,
    pub ps3_updates: Arc<dyn Ps3UpdatesApi>,
    /// The metadata cloud: sync, owner token, publish / suggest, suggestions (main/metadata-cloud/service.ts).
    pub metadata_cloud: Arc<dyn MetadataCloudApi>,
    /// Wake with the Xbox button (main/controller-wake).
    pub controller_wake: Arc<dyn ControllerWakeApi>,
    /// The home button, the overlay and what it controls (main/overlay/suite.ts).
    pub overlay: Arc<dyn OverlayApi>,
    /// The overlay's Friends tab: Steam friends and Steam's chat (main/friends/steam-friends.ts).
    pub friends: Arc<dyn FriendsApi>,
    /// The in-app web viewer of the game page's Steam links (main/web-viewer).
    pub web_viewer: Arc<dyn WebViewerApi>,
    /// Steam tags: a refreshed game whose Steam answer predates the Workshop flag is read again, and a game page
    /// asks Steam about its Workshop when that is not known (scrapers/steam-tags).
    pub steam_tags: Option<Arc<dyn SteamTagsApi>>,
    /// Review scores: Refresh reads the IGDB scores again (scrapers/review-scores.ts; kept as they are otherwise).
    pub ratings: Option<Arc<dyn RatingsApi>>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    pub window: Arc<dyn WindowApi>,
    /// The app's own Exit: hides to the tray while Minimize to tray is on, quits otherwise (main/tray.ts).
    pub exit_app: Arc<dyn Fn() + Send + Sync>,
    /// The main window's page parking (main/window-park.ts). Absent where there is no main window to park
    /// (Android): the calls do nothing.
    pub window_park: Option<AppServicesWindowPark>,
    /// Shows the Windows touch keyboard; implemented in main_process.rs.
    pub show_touch_keyboard: Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>,
}

/// `Date.now()`.
fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date(ms).toISOString()`.
fn iso_of_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `tMain`, as the translator shared code takes.
fn main_translator() -> Translate {
    Arc::new(|key, vars| t_main(key, vars))
}

/// The IGDB login's change stamp (streaming/igdb-login-sync.ts: the newest change wins between paired PCs), set
/// here, where the user's own edits arrive: when the patch changes the client ID or secret, it gets the time; a
/// stamp the renderer sent is never taken (only an edit or a pair taken from another PC sets one).
///
/// PORT-NOTE: the typed patch always carries both the client ID and the secret (TS could send one of them); an
/// unstamped patch leaves the saved stamp as it is, since the store merges the patch as JSON and an absent
/// `changedAt` is not written.
pub fn stamp_igdb_change(parsed: &mut SettingsPatch, current: &Settings, now: i64) {
    let Some(igdb) = parsed
        .scrapers
        .as_mut()
        .and_then(|scrapers| scrapers.igdb.as_mut())
    else {
        return;
    };
    igdb.changed_at = None;
    let was = &current.scrapers.igdb;
    let changed = |next: &str, before: &str| js_trim(next) != js_trim(before);
    if changed(&igdb.client_id, &was.client_id) || changed(&igdb.client_secret, &was.client_secret)
    {
        igdb.changed_at = Some(iso_of_ms(now));
    }
}

static EMULATOR_SETUP_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z0-9_]{1,40}$").expect("static regex"));
static HEAD_SHA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("static regex"));
static HOLD_ID: LazyLock<Regex> =
    // Both cases spelled out: `(?i)` would also take the Unicode look-alikes of `k` and `s`, which `/i` did not.
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{6,64}$").expect("static regex"));
static ADDED_RECOMP_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^github:[a-z0-9-]{1,39}/[a-z0-9._-]{1,100}$").expect("static regex")
});
static EXTERNAL_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(https?|steam|com\.epicgames\.launcher|goggalaxy|origin2|link2ea|battlenet|uplay|ms-settings|ms-windows-store):",
    )
    .expect("static regex")
});

/// `convertDirectionSchema`.
fn check_convert_direction(platform_id: &str, pair_id: &str) -> anyhow::Result<()> {
    string_between("platformId", platform_id, 1, 50)?;
    string_between("pairId", pair_id, 1, 80)?;
    Ok(())
}

/// `parkResumeSchema`: only pages that open again from their ids.
fn check_park_resume(state: &ParkResumeState) -> anyhow::Result<()> {
    at_most("modals", &state.modals, 20)?;
    for modal in &state.modals {
        match modal {
            ParkResumeModal::Detail { game_id } => {
                id_schema(game_id)?;
            }
            ParkResumeModal::Settings { section } => {
                if let Some(section) = section {
                    string_between("section", section, 0, 100)?;
                }
            }
            ParkResumeModal::Recomp { game_id, recomp_id } => {
                id_schema(game_id)?;
                if let Some(recomp_id) = recomp_id {
                    string_between("recompId", recomp_id, 0, 500)?;
                }
            }
            ParkResumeModal::RecompBrowser
            | ParkResumeModal::VrBrowser
            | ParkResumeModal::Quickpanel => {}
        }
    }
    string_between("search", &state.search, 0, 500)?;
    Ok(())
}

/// A path as the screens get it.
fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `void promise.catch(report)`: the work starts now, as the original's call did (what it does before its first
/// wait has happened when this returns), and goes on in the background; its failure goes to `report`.
async fn start_detached<T, F>(work: F, report: impl FnOnce(anyhow::Error) + Send + 'static)
where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let mut work: BoxFuture<'static, anyhow::Result<T>> =
        Box::pin(crate::main_process::caught(work));
    match futures::poll!(&mut work) {
        std::task::Poll::Ready(Ok(_)) => {}
        std::task::Poll::Ready(Err(err)) => report(err),
        std::task::Poll::Pending => {
            tokio::spawn(async move {
                if let Err(err) = work.await {
                    report(err);
                }
            });
        }
    }
}

/// The main-process implementation of every invokable PlayOutApi method (`ApiHandlers` of register.ts): what
/// [`create_handlers`] gives.
pub struct ApiHandlers {
    s: AppServices,
}

pub fn create_handlers(s: AppServices) -> ApiHandlers {
    ApiHandlers { s }
}

impl ApiHandlers {
    /// The services the handlers were made over.
    pub fn services(&self) -> &AppServices {
        &self.s
    }

    fn win(&self) -> Option<BrowserWindow> {
        self.s.window.get()
    }

    /// While the Emulation folder is being moved nothing may start writing into it (a game or emulator, a setup, a
    /// conversion, a recompilation install or save sync, a ROM download): refused with a translated message.
    fn not_while_moving(&self) -> anyhow::Result<()> {
        if self.s.emulation_move.as_ref().is_some_and(|mv| mv.moving()) {
            bail!(t_main("mainEmulationMove.busy.moving", None));
        }
        Ok(())
    }

    /// A host-only game (`remote:` id) as its host offers it; None for any other id. Unknown host game: an error.
    async fn remote_game(&self, id: &str) -> anyhow::Result<Option<Game>> {
        if !adapters::is_remote_game_id(id) {
            return Ok(None);
        }
        match self.s.streaming.remote_game_base(id).await? {
            Some(game) => Ok(Some(game)),
            None => bail!("Unknown game {id}"),
        }
    }

    fn emit_launch_error(
        &self,
        game_id: &str,
        error: &LaunchError,
        launch_option_id: Option<&str>,
    ) {
        self.s
            .events
            .emit(PlayOutEvent::LaunchError(LaunchErrorPayload {
                game_id: game_id.to_string(),
                error: error.clone(),
                launch_option_id: launch_option_id.map(str::to_string),
            }));
    }

    /// A launch that did not start, told to the screens ('launch:error') and answered.
    fn launch_refused(
        &self,
        game_id: &str,
        kind: LaunchErrorKind,
        message: String,
    ) -> LaunchResult {
        let error = LaunchError {
            kind,
            message,
            emulator_id: None,
            core_file: None,
        };
        self.emit_launch_error(game_id, &error, None);
        LaunchResult {
            ok: false,
            error: Some(error),
            started_at: None,
        }
    }

    /// One folder or file picked in a dialog on `owner`; None when it was cancelled.
    async fn pick_one(
        &self,
        owner: Option<BrowserWindow>,
        options: OpenDialogOptions,
    ) -> anyhow::Result<Option<String>> {
        let result = show_open_dialog(owner.as_ref(), options).await?;
        if result.canceled {
            return Ok(None);
        }
        Ok(result
            .file_paths
            .first()
            .map(|path| path_text(path))
            .filter(|path| !path.is_empty()))
    }

    /// The art a merge reported on this PC, copied into the cache and set on its game.
    async fn import_local_media(&self, items: &[MergedLocalMedia]) {
        for item in items {
            let url = self
                .s
                .image_cache
                .import_local(&item.game_id, item.kind, &item.path)
                .await;
            if let Some(url) = url.filter(|url| !url.is_empty()) {
                self.s
                    .library
                    .set_media(&item.game_id, item.kind, Some(&url));
            }
        }
    }

    /// "Refresh missing" (scrapers/missing-art.ts `queueMissing(library, metadata, log, why)`).
    // PORT-NOTE: written out here over the handlers' own view of the library and the metadata service (the
    // original took them structurally); the ids come from the same `missingTargets`.
    fn queue_missing(&self, why: &str) -> u32 {
        let targets = adapters::missing_targets(&self.s.library.games());
        // The user asked: games that failed a moment ago and the back-offs of cover-less games are not waited out.
        let queued = if targets.is_empty() {
            0
        } else {
            self.s.metadata.enqueue(
                &targets,
                EnqueueRequest {
                    retry_failed: Some(true),
                    missing_art: Some(true),
                    ..Default::default()
                },
            )
        };
        self.s.log.info(format!(
            "{why}: {queued} of {} game(s) without finished metadata or with missing art queued",
            targets.len()
        ));
        queued
    }
}

#[async_trait]
impl PlayOutApi for ApiHandlers {
    // --- library -------------------------------------------------------------
    // Every game sent to the screens goes through library_game (shared/library_game.rs): the long fields only the
    // game page shows stay here and come with get_game_details. LibraryService itself keeps giving main the full
    // games.
    async fn get_library(&self) -> ApiResult<ScreenLibrarySnapshot> {
        Ok(screen_snapshot(&self.s.library.snapshot()))
    }

    async fn get_game(&self, id: &str) -> ApiResult<Option<LibraryGame>> {
        let game = self.s.library.get_game_view(id_schema(id)?);
        Ok(game.map(|game| library_game(&game)))
    }

    async fn get_game_details(&self, id: &str) -> ApiResult<Option<GameDetails>> {
        let game_id = id_schema(id)?;
        // A paired host's game: the host's fields with this PC's cloud and the user's own edit laid over
        // (view_remote).
        let remote = self.remote_game(game_id).await.unwrap_or(None);
        let game = match remote {
            Some(remote) => Some(self.s.library.view_remote(&remote)),
            None => self.s.library.get_game_view(game_id),
        };
        Ok(game.map(|game| game_details(&game)))
    }

    async fn update_game(&self, id: &str, patch: GameUserPatch) -> ApiResult<LibraryGame> {
        let id = id_schema(id)?;
        let patch = parse_user_patch(&serde_json::to_value(&patch)?)?;
        // The renderer's patch is the user's own: a favourite turned on or off is stamped for the favourites sync.
        let updated = self.s.library.update_game(id, patch, true)?;
        Ok(library_game(&self.s.library.view(&updated)))
    }

    // The game page's Edit sheet (shared/metadata_edit.rs): the user's own metadata corrections. A paired host's
    // game (`remote:` id) has no record here: its edit goes to this PC's remote edits
    // (main/metadata-edits/remote-edits.ts).
    async fn get_metadata_layers(&self, id: &str) -> ApiResult<MetadataLayers> {
        let game_id = id_schema(id)?;
        Ok(match self.remote_game(game_id).await? {
            Some(remote) => self.s.library.remote_metadata_layers(&remote)?,
            None => self.s.library.metadata_layers(game_id)?,
        })
    }

    async fn set_metadata_edit(
        &self,
        id: &str,
        edit: MetadataEdit,
        clear: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        let game_id = id_schema(id)?;
        let parsed = adapters::parse_metadata_edit(&edit)?;
        if let Some(fields) = clear {
            at_most("clear", fields, 50)?;
        }
        let game = match self.remote_game(game_id).await? {
            Some(remote) => self
                .s
                .library
                .set_remote_metadata_edit(&remote, parsed, clear)?,
            None => self.s.library.set_metadata_edit(game_id, parsed, clear)?,
        };
        Ok(library_game(&game))
    }

    async fn clear_metadata_edit(
        &self,
        id: &str,
        fields: Option<&[MetadataEditField]>,
    ) -> ApiResult<LibraryGame> {
        let game_id = id_schema(id)?;
        if let Some(fields) = fields {
            at_most("fields", fields, 50)?;
        }
        let game = match self.remote_game(game_id).await? {
            Some(remote) => self.s.library.clear_remote_metadata_edit(&remote, fields)?,
            None => self.s.library.clear_metadata_edit(game_id, fields)?,
        };
        Ok(library_game(&game))
    }

    // --- metadata cloud (main/metadata-cloud) -----------------------------------------------------
    async fn get_metadata_cloud_status(&self) -> ApiResult<MetadataCloudStatus> {
        Ok(self.s.metadata_cloud.status())
    }

    async fn set_metadata_cloud_config(
        &self,
        patch: MetadataCloudConfigPatch,
    ) -> ApiResult<MetadataCloudStatus> {
        if let Some(relay_url) = &patch.relay_url {
            string_between("relayUrl", relay_url, 0, 500)?;
        }
        if let Some(Some(token)) = &patch.token {
            string_between("token", token, 0, 400)?;
        }
        Ok(self.s.metadata_cloud.set_config(patch).await?)
    }

    async fn check_metadata_cloud_token(&self) -> ApiResult<MetadataCloudStatus> {
        Ok(self.s.metadata_cloud.check_token().await?)
    }

    async fn sync_metadata_cloud(&self) -> ApiResult<MetadataCloudStatus> {
        Ok(self.s.metadata_cloud.sync().await?)
    }

    async fn list_metadata_suggestions(&self) -> ApiResult<Vec<MetadataSuggestion>> {
        Ok(self.s.metadata_cloud.suggestions().await?)
    }

    async fn resolve_metadata_suggestion(
        &self,
        number: i64,
        action: MetadataSuggestionAction,
        head_sha: &str,
    ) -> ApiResult<()> {
        if number <= 0 {
            return Err(anyhow!("number: must be greater than 0").into());
        }
        int_between("number", number as f64, 1.0, 1e9)?;
        if !HEAD_SHA.is_match(head_sha) {
            return Err(anyhow!("headSha: not a commit id").into());
        }
        Ok(self
            .s
            .metadata_cloud
            .resolve_suggestion(number, action, head_sha)
            .await?)
    }

    async fn share_metadata_relay_url(&self) -> ApiResult<()> {
        Ok(self.s.metadata_cloud.share_relay_url().await?)
    }

    async fn remove_game(&self, id: &str) -> ApiResult<()> {
        let game_id = id_schema(id)?;
        self.s.image_cache.remove(game_id, None, false).await?;
        self.s.library.remove_game(game_id);
        Ok(())
    }

    // Only the id crosses: every path is derived from the library record in main (services/local-delete.ts).
    async fn get_local_delete_plan(&self, id: &str) -> ApiResult<LocalDeletePlan> {
        Ok(self.s.local_delete.plan(id_schema(id)?).await?)
    }

    async fn delete_game_locally(
        &self,
        id: &str,
        options: Option<LocalDeleteOptions>,
    ) -> ApiResult<LocalDeleteResult> {
        Ok(self.s.local_delete.run(id_schema(id)?, options).await?)
    }

    async fn update_ps3_game(&self, game_id: &str) -> ApiResult<Ps3UpdateResult> {
        Ok(self
            .s
            .ps3_updates
            .update_ps3_game(id_schema(game_id)?)
            .await?)
    }

    async fn get_sessions(&self, game_id: &str) -> ApiResult<Vec<PlaySession>> {
        Ok(self.s.library.get_sessions(id_schema(game_id)?))
    }

    // --- sources / scanning ----------------------------------------------------
    async fn get_sources(&self) -> ApiResult<Vec<SourceStatus>> {
        Ok(self.s.scan.source_statuses().await?)
    }

    async fn scan_sources(&self, ids: Option<&[SourceId]>) -> ApiResult<ScanResult> {
        // On a client, a full Scan ("Scan all now", Add games) also has every paired host rescan its library, in
        // the background: its games arrive by themselves once its scan ends ('streaming:library'), and this scan's
        // answer never waits on a host. One source's Scan, and a PC with no host (a host itself), scan only this PC.
        if ids.is_none() {
            let streaming = self.s.streaming.clone();
            let log = self.s.log.clone();
            start_detached(async move { streaming.scan_hosts().await }, move |err| {
                log.warn_with("scanning the hosts failed", format!("{err:#}"))
            })
            .await;
        }
        // A scan finds games; it never changes the metadata of games already matched (only Refresh metadata does).
        Ok(self.s.scan.run(ids).await?)
    }

    async fn generate_folders(
        &self,
        kind: GenerateFoldersKind,
    ) -> ApiResult<Option<GenerateFoldersResult>> {
        let which = match kind {
            GenerateFoldersKind::Roms => GeneratedFolderKind::Roms,
            GenerateFoldersKind::Emulation => GeneratedFolderKind::Emulation,
        };
        let title = match which {
            GeneratedFolderKind::Roms => t_main("mainDialogs.romsFolder.title", None),
            GeneratedFolderKind::Emulation => t_main("mainDialogs.emulationFolder.title", None),
        };
        // PORT-NOTE: the original asserted the main window (`win()!`); without one the dialog opens unowned.
        let picked = show_open_dialog(
            self.win().as_ref(),
            OpenDialogOptions {
                title: Some(title),
                button_label: Some(t_main("mainDialogs.createHere", None)),
                properties: vec![
                    OpenDialogProperty::OpenDirectory,
                    OpenDialogProperty::CreateDirectory,
                ],
                ..Default::default()
            },
        )
        .await?;
        let parent = if picked.canceled {
            None
        } else {
            picked
                .file_paths
                .into_iter()
                .next()
                .filter(|path| !path.as_os_str().is_empty())
        };
        let Some(parent) = parent else {
            return Ok(None);
        };
        let system_ids: Vec<String> = self
            .s
            .emulation
            .systems()
            .into_iter()
            .map(|system| system.id)
            .collect();
        // Never inside PlayOut's install or data folder (an uninstall or a new PC would lose it).
        if which == GeneratedFolderKind::Emulation {
            if let Some(emulation_move) = &self.s.emulation_move {
                let target = path_text(&generated_folder_path(which, &parent));
                emulation_move.validate(Some(&target))?;
            }
        }
        let made = generate_folders(which, &parent, &system_ids).await?;
        let path = path_text(&made.path);
        // A generated Emulation folder is the one in use from now on (Convert's keys and BIOS files).
        if which == GeneratedFolderKind::Emulation {
            self.s.settings.update(SettingsPatch {
                library: Some(LibrarySettingsPatch {
                    emulation_dir: Some(Some(path.clone())),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        Ok(Some(GenerateFoldersResult {
            path,
            created: made.created,
            existing: made.existing,
        }))
    }

    async fn plan_emulation_move(
        &self,
        request: EmulationMoveRequest,
    ) -> ApiResult<EmulationMovePlan> {
        if let Some(picked) = &request.picked {
            string_between("picked", picked, 1, 4096)?;
        }
        let Some(emulation_move) = &self.s.emulation_move else {
            return Err(anyhow!("not available").into());
        };
        Ok(emulation_move.plan(request).await?)
    }

    async fn start_emulation_move(
        &self,
        to: &str,
        mode: EmulationMoveMode,
    ) -> ApiResult<EmulationMoveResult> {
        let Some(emulation_move) = &self.s.emulation_move else {
            return Err(anyhow!("not available").into());
        };
        Ok(emulation_move
            .start(string_between("to", to, 1, 4096)?, mode)
            .await?)
    }

    async fn cancel_emulation_move(&self) -> ApiResult<()> {
        if let Some(emulation_move) = &self.s.emulation_move {
            emulation_move.cancel();
        }
        Ok(())
    }

    async fn get_emulation_folder_offer(&self) -> ApiResult<Option<EmulationFolderOffer>> {
        Ok(match &self.s.emulation_move {
            Some(emulation_move) => emulation_move.offer().await,
            None => None,
        })
    }

    async fn answer_emulation_folder_offer(&self) -> ApiResult<()> {
        if let Some(emulation_move) = &self.s.emulation_move {
            emulation_move.answer_offer().await?;
        }
        Ok(())
    }

    async fn add_manual_game(&self, input: AddManualGameInput) -> ApiResult<LibraryGame> {
        path_schema(&input.exe_path)?;
        if let Some(title) = &input.title {
            string_between("title", title, 0, 300)?;
        }
        if let Some(args) = &input.args {
            string_between("args", args, 0, 2000)?;
        }
        if let Some(cwd) = &input.cwd {
            string_between("cwd", cwd, 0, 4096)?;
        }
        let scanned = self.s.providers.manual_add_game(input).await?;
        let external_id = scanned.external_id.clone();
        let merge = self.s.library.merge_manual_scan(vec![scanned]);
        self.s
            .library
            .register_platforms(self.s.providers.manual_platforms());
        let game = self
            .s
            .library
            .games()
            .into_iter()
            .find(|g| g.source == SourceId::Manual && g.external_id == external_id);
        let Some(game) = game else {
            return Err(anyhow!(t_main("mainDialogs.gameNotAdded", None)).into());
        };
        self.import_local_media(&merge.local_media).await;
        if self.s.settings.get().scrapers.auto_scrape {
            self.s
                .metadata
                .enqueue(&[game.id.clone()], EnqueueRequest::default());
        }
        Ok(library_game(&self.s.library.view(&game)))
    }

    async fn add_games_from_folder(&self, folder: &str) -> ApiResult<Vec<LibraryGame>> {
        let scanned = self
            .s
            .providers
            .manual_scan_folder(path_schema(folder)?)
            .await?;
        if scanned.is_empty() {
            return Ok(Vec::new());
        }
        let ids: std::collections::HashSet<String> =
            scanned.iter().map(|g| g.external_id.clone()).collect();
        let merge = self.s.library.merge_manual_scan(scanned);
        self.s
            .library
            .register_platforms(self.s.providers.manual_platforms());
        let games: Vec<Game> = self
            .s
            .library
            .games()
            .into_iter()
            .filter(|g| g.source == SourceId::Manual && ids.contains(&g.external_id))
            .collect();
        self.import_local_media(&merge.local_media).await;
        if !merge.new_game_ids.is_empty() && self.s.settings.get().scrapers.auto_scrape {
            self.s
                .metadata
                .enqueue(&merge.new_game_ids, EnqueueRequest::default());
        }
        let shown: Vec<Game> = games.iter().map(|g| self.s.library.view(g)).collect();
        Ok(library_games(&shown))
    }

    // --- store accounts / installs (ARCHITECTURE.md §4.8) -----------------------
    async fn get_accounts(&self) -> ApiResult<Vec<AccountStatus>> {
        Ok(self.s.accounts.get_accounts().await?)
    }

    async fn sign_in(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        Ok(self.s.accounts.sign_in(source).await?)
    }

    async fn sign_out(&self, source: StoreSourceId) -> ApiResult<AccountStatus> {
        Ok(self.s.accounts.sign_out(source).await?)
    }

    async fn import_owned(
        &self,
        sources: Option<&[StoreSourceId]>,
    ) -> ApiResult<ImportOwnedResult> {
        // `storeSourcesSchema`: no more sources than there are stores.
        if let Some(sources) = sources {
            at_most("sources", sources, StoreSourceId::ALL.len())?;
        }
        Ok(self
            .s
            .accounts
            .import_owned(sources.map(<[StoreSourceId]>::to_vec))
            .await?)
    }

    async fn install_game(&self, id: &str) -> ApiResult<InstallResult> {
        Ok(self.s.installs.install_game(id_schema(id)?).await?)
    }

    async fn steam_dlc(&self, game_id: &str) -> ApiResult<SteamDlcInfo> {
        Ok(self.s.steam_dlc.steam_dlc(id_schema(game_id)?).await?)
    }

    async fn set_steam_dlc(&self, game_id: &str, disabled: &[i64]) -> ApiResult<SteamDlcResult> {
        let game_id = id_schema(game_id)?;
        // `steamDlcIdsSchema`: Steam DLC app ids to turn off.
        at_most("disabled", disabled, 2000)?;
        if disabled.iter().any(|app_id| *app_id <= 0) {
            return Err(anyhow!("disabled: every app id must be greater than 0").into());
        }
        Ok(self.s.steam_dlc.set_steam_dlc(game_id, disabled).await?)
    }

    async fn open_steam_dlc_page(&self, game_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .steam_dlc
            .open_steam_dlc_page(id_schema(game_id)?)
            .await?)
    }

    async fn upgrade_status(&self, game_id: &str) -> ApiResult<UpgradeStatus> {
        Ok(self.s.upgrades.upgrade_status(id_schema(game_id)?).await?)
    }

    async fn run_upgrade(&self, game_id: &str, action: UpgradeAction) -> ApiResult<UpgradeStatus> {
        // `upgradeActionSchema`: the action's kinds and algorithms are its type here.
        Ok(self
            .s
            .upgrades
            .run_upgrade(id_schema(game_id)?, action)
            .await?)
    }

    async fn cancel_upgrade(&self, game_id: &str) -> ApiResult<()> {
        Ok(self.s.upgrades.cancel_upgrade(id_schema(game_id)?).await?)
    }

    async fn get_storage_drives(&self) -> ApiResult<Vec<StorageDrive>> {
        Ok((self.s.storage_drives)().await)
    }

    async fn cancel_install_tracking(&self, id: &str) -> ApiResult<()> {
        self.s.installs.cancel_install_tracking(id_schema(id)?);
        Ok(())
    }

    async fn get_installs(&self) -> ApiResult<Vec<InstallProgress>> {
        Ok(self.s.installs.get_installs())
    }

    async fn get_install_queue(&self) -> ApiResult<Vec<InstallQueueEntry>> {
        Ok(self.s.installs.get_install_queue())
    }

    // Queue ids are store ids or the longer `remote:` ids of a host's ROM games.
    async fn remove_from_install_queue(&self, game_id: &str) -> ApiResult<()> {
        self.s
            .installs
            .remove_from_install_queue(stream_id_schema(game_id)?);
        Ok(())
    }

    async fn move_in_install_queue(&self, game_id: &str, delta: i32) -> ApiResult<()> {
        let game_id = stream_id_schema(game_id)?;
        if delta != -1 && delta != 1 {
            return Err(anyhow!("delta: must be -1 or 1").into());
        }
        self.s.installs.move_in_install_queue(game_id, delta);
        Ok(())
    }

    // None: every game of the queue.
    async fn pause_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        let game_id = game_id.map(stream_id_schema).transpose()?;
        self.s.installs.pause_install(game_id);
        Ok(())
    }

    async fn resume_install(&self, game_id: Option<&str>) -> ApiResult<()> {
        let game_id = game_id.map(stream_id_schema).transpose()?;
        self.s.installs.resume_install(game_id);
        Ok(())
    }

    // --- emulation -------------------------------------------------------------
    async fn get_systems(&self) -> ApiResult<Vec<SystemInfo>> {
        Ok(self
            .s
            .emulation
            .system_infos(&self.s.library.game_counts_by_platform())
            .await?)
    }

    async fn get_emulators(&self) -> ApiResult<Vec<EmulatorStatus>> {
        Ok(self.s.emulation.emulators().await?)
    }

    async fn set_emulator_path(
        &self,
        emulator_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<EmulatorStatus>> {
        let id = string_between("emulatorId", emulator_id, 1, 100)?.to_string();
        let value = path.map(path_schema).transpose()?.map(str::to_string);
        let mut overrides = self.s.settings.get().emulators.overrides;
        match value {
            Some(value) => {
                overrides.insert(id, value);
            }
            None => {
                overrides.shift_remove(&id);
            }
        }
        self.s.settings.mutate(Box::new(move |d: &mut Settings| {
            d.emulators.overrides = overrides;
        }));
        Ok(self.s.emulation.emulators().await?)
    }

    async fn get_emulator_setup(&self) -> ApiResult<EmulatorSetupStatus> {
        Ok(self.s.emulator_setup.status().await?)
    }

    async fn setup_emulators(&self, ids: Option<&[String]>) -> ApiResult<EmulatorSetupStatus> {
        self.not_while_moving()?;
        // `emulatorSetupIdsSchema`.
        if let Some(ids) = ids {
            at_most("ids", ids, 20)?;
            if let Some(bad) = ids.iter().find(|id| !EMULATOR_SETUP_ID.is_match(id)) {
                return Err(anyhow!("ids: '{bad}' is not an emulator id").into());
            }
        }
        // Runs in the background ('emulator-setup:progress'); the status shows the requested emulators as
        // installing.
        let setup = self.s.emulator_setup.clone();
        let log = self.s.log.clone();
        let wanted = ids.map(<[String]>::to_vec);
        start_detached(async move { setup.setup(wanted).await }, move |err| {
            log.error_with("emulator setup failed", format!("{err:#}"))
        })
        .await;
        Ok(self.s.emulator_setup.status().await?)
    }

    async fn update_emulators(&self) -> ApiResult<EmulatorSetupStatus> {
        self.not_while_moving()?;
        // Resolves when the run ends, with its report (the status's lastUpdate); the progress goes out meanwhile
        // ('emulator-setup:progress', stage 'updates'). update() never rejects.
        Ok(self.s.emulator_setup.update().await?)
    }

    async fn import_esde(&self) -> ApiResult<ImportResult> {
        let roms: Vec<Game> = self
            .s
            .library
            .games()
            .into_iter()
            .filter(|g| g.source == SourceId::Rom)
            .collect();
        let imported = self.s.emulation.import_esde(&roms).await?;
        // System-wide <alternativeEmulator> labels become the preferred emulator, but never override a user's
        // choice.
        let current = self.s.settings.get().emulators.preferred;
        let to_set: Vec<(String, String)> = imported
            .preferred_emulators
            .iter()
            .filter(|(system, _)| current.get(*system).map_or(true, |id| id.is_empty()))
            .map(|(system, id)| (system.clone(), id.clone()))
            .collect();
        if !to_set.is_empty() {
            self.s.settings.mutate(Box::new(move |d: &mut Settings| {
                for (system, id) in to_set {
                    d.emulators.preferred.insert(system, id);
                }
            }));
        }
        let mut media_copied = 0;
        for update in &imported.updates {
            self.s.library.apply_imported_metadata(update)?;
            self.s.library.apply_imported_state(update);
            for (kind, path) in &update.local_media {
                if path.is_empty() {
                    continue;
                }
                let url = self
                    .s
                    .image_cache
                    .import_local(&update.game_id, *kind, path)
                    .await;
                if let Some(url) = url.filter(|url| !url.is_empty()) {
                    self.s.library.set_media(&update.game_id, *kind, Some(&url));
                    media_copied += 1;
                }
            }
        }
        let message = match imported
            .esde_home
            .as_deref()
            .filter(|home| !home.is_empty())
        {
            Some(home) => t_main(
                "mainDialogs.esde.imported",
                Some(&translate_vars! { "folder" => home }),
            ),
            None => t_main("mainDialogs.esde.notFound", None),
        };
        Ok(ImportResult {
            games_updated: imported.updates.len() as i64,
            media_copied,
            message: Some(message),
        })
    }

    // --- launching -------------------------------------------------------------
    async fn launch_game(
        &self,
        id: &str,
        options: Option<LaunchGameOptions>,
    ) -> ApiResult<LaunchResult> {
        let game = self.s.library.require_game(id_schema(id)?)?;
        if self.s.emulation_move.as_ref().is_some_and(|mv| mv.moving()) {
            return Ok(self.launch_refused(
                &game.id,
                LaunchErrorKind::Failed,
                t_main("mainEmulationMove.busy.moving", None),
            ));
        }
        // A recompilation of it is installed (its disc image may also have gone to the Recycle Bin, or been moved
        // into the recompilation's folder by hand): Play starts the recompilation, unless an emulator was picked
        // (Play menu).
        let picked_emulator = options
            .as_ref()
            .is_some_and(|options| options.emulator_id.is_some());
        let in_place = if picked_emulator {
            recomp_in_place_of(&game)
        } else {
            recomp_to_play(&game)
        };
        // An owned-only record carries the store's install URI as its launch; only the Install path may open it.
        if !game.installed && in_place.is_none() {
            return Ok(self.launch_refused(
                &game.id,
                LaunchErrorKind::FileMissing,
                t_main("mainDialogs.launch.notInstalled", None),
            ));
        }
        if let Some(options) = &options {
            if let Some(emulator_id) = &options.emulator_id {
                string_between("emulatorId", emulator_id, 0, 100)?;
            }
            if let Some(launch_option_id) = &options.launch_option_id {
                option_id_schema(launch_option_id)?;
            }
        }
        // A picked emulator or a recompilation starts what it starts: launch options are for PC games only.
        let is_emulator_game = matches!(game.launch, LaunchSpec::Emulator { .. });
        let opts = options.map(|parsed| {
            let emulator_id = parsed.emulator_id.clone().filter(|id| !id.is_empty());
            if emulator_id.is_some() || is_emulator_game {
                LaunchGameOptions {
                    emulator_id,
                    launch_option_id: None,
                }
            } else {
                parsed
            }
        });
        if let Some(in_place) = in_place {
            let started = self
                .s
                .recomp
                .launch_recomp(&game.id, Some(&in_place))
                .await?;
            let message = match started {
                RecompLaunchResult::Ok { .. } => {
                    return Ok(LaunchResult {
                        ok: true,
                        error: None,
                        started_at: Some(iso_of_ms(now_ms())),
                    });
                }
                RecompLaunchResult::NeedsFiles { .. } => {
                    t_main("mainDialogs.launch.recompNeedsFiles", None)
                }
                RecompLaunchResult::ChooseExe { .. } => {
                    t_main("mainDialogs.launch.recompChooseExe", None)
                }
                RecompLaunchResult::SaveConflict { .. } => {
                    t_main("mainDialogs.launch.recompSaveConflict", None)
                }
                RecompLaunchResult::Failed {
                    reason: RecompLaunchFailure::NotInstalled,
                    message,
                } => {
                    let advice = if game.rom_removed.is_some() {
                        t_main("mainDialogs.launch.recompImageInRecycleBin", None)
                    } else if recomp_only_key(&game).is_some() {
                        t_main("mainDialogs.launch.recompReinstall", None)
                    } else {
                        t_main("mainDialogs.launch.recompReinstallOrRestore", None)
                    };
                    format!("{message} {advice}")
                }
                RecompLaunchResult::Failed { message, .. } => message,
            };
            return Ok(self.launch_refused(&game.id, LaunchErrorKind::Failed, message));
        }
        let emulator_id = opts
            .as_ref()
            .and_then(|o| o.emulator_id.clone())
            .filter(|id| !id.is_empty());
        let launch_option_id = opts
            .as_ref()
            .and_then(|o| o.launch_option_id.clone())
            .filter(|id| !id.is_empty());
        // Offline Mode (Settings › Library): a PC game of this PC starts through Offline Mode's PeerParty, unless
        // it has anti-cheat (or its anti-cheat can't be checked), no program PeerParty can start, or another
        // PeerParty runs: then it starts normally below, with a notice saying why. Emulated games, recompilations
        // (above) and another PC's games are never touched; a stream for a paired PC starts through the launcher
        // directly.
        let mut offline_notice: Option<String> = None;
        if self.s.settings.get().library.offline_mode
            && emulator_id.is_none()
            && !is_emulator_game
            && game.source != SourceId::Rom
            && game.remote.is_none()
        {
            let offline = self
                .s
                .peer_party
                .play_offline(&game.id, launch_option_id.as_deref())
                .await?;
            match offline {
                OfflinePlayOutcome::Started { result } => return Ok(result),
                OfflinePlayOutcome::Failed { result } => {
                    if let Some(error) = &result.error {
                        self.emit_launch_error(&game.id, error, launch_option_id.as_deref());
                    }
                    return Ok(result);
                }
                OfflinePlayOutcome::Normal { notice } => offline_notice = notice,
            }
        }
        let result = self.s.launcher.launch(&game, opts).await?;
        if !result.ok {
            if let Some(error) = &result.error {
                self.emit_launch_error(&game.id, error, launch_option_id.as_deref());
            }
        } else if let Some(message) = offline_notice.filter(|notice| !notice.is_empty()) {
            self.s.events.emit(PlayOutEvent::PeerpartyOfflineNotice(
                PeerpartyOfflineNoticePayload {
                    game_id: game.id.clone(),
                    title: game.title.clone(),
                    message,
                },
            ));
        }
        Ok(result)
    }

    async fn set_launch_default(
        &self,
        id: &str,
        option_id: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        let game = self.s.library.require_game(id_schema(id)?)?;
        let mut current = game.user.launch.clone().unwrap_or_default();
        match option_id {
            None => {
                current.default_id = None;
                current.always_ask = Some(true);
            }
            Some(option_id) => {
                let wanted = option_id_schema(option_id)?;
                if !play_choices(&game).iter().any(|o| o.id == wanted) {
                    return Err(anyhow!(t_main(
                        "mainLauncher.optionGone",
                        Some(&translate_vars! { "title" => game.title.as_str() }),
                    ))
                    .into());
                }
                current.default_id = Some(wanted.to_string());
                current.always_ask = None;
            }
        }
        let updated = self.s.library.update_game(
            &game.id,
            GameUserPatch {
                user: Some(GameUserDataPatch {
                    launch: Some(Some(current)),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
        )?;
        Ok(library_game(&self.s.library.view(&updated)))
    }

    async fn find_launch_programs(&self, id: &str) -> ApiResult<LibraryGame> {
        let game = self.s.library.require_game(id_schema(id)?)?;
        if game.source != SourceId::Manual || !game.installed || game.remote.is_some() {
            return Ok(library_game(&self.s.library.view(&game)));
        }
        let options = self.s.providers.manual_find_programs(&game).await?;
        let updated = self.s.library.set_launch_options(&game.id, options)?;
        Ok(library_game(&self.s.library.view(&updated)))
    }

    async fn get_running_game(&self) -> ApiResult<Option<RunningGame>> {
        Ok(self.s.launcher.running())
    }

    // --- metadata --------------------------------------------------------------
    async fn refresh_metadata(
        &self,
        ids: Option<&[String]>,
        options: Option<RefreshMetadataOptions>,
    ) -> ApiResult<RefreshMetadataResult> {
        let force = options.and_then(|options| options.force) == Some(true);
        if let Some(game_ids) = ids {
            // The user asked: a game that failed a moment ago is tried again (automatic enqueues back off instead).
            for id in game_ids {
                id_schema(id)?;
            }
            let queued = self.s.metadata.enqueue(
                game_ids,
                EnqueueRequest {
                    force: Some(force),
                    retry_failed: Some(true),
                    missing_art: None,
                },
            );
            // The Workshop link's answer for games read before it was (no background re-read: on Refresh only).
            if let Some(steam_tags) = &self.s.steam_tags {
                steam_tags.refreshed(game_ids);
            }
            // The game's Refresh reads its IGDB review score again (otherwise kept as it is: review-scores.ts).
            if force {
                if let Some(ratings) = &self.s.ratings {
                    ratings.refresh_igdb(Some(game_ids));
                }
            }
            return Ok(RefreshMetadataResult { queued });
        }
        // "Refresh missing": games whose metadata never finished (not only 'none'/'failed': a game left 'pending' by
        // an interrupted run too; enqueue dedupes ids already queued or active) and matched games missing any art
        // (cover, hero, logo, icon), which run the art fill for those kinds only (missing-art.ts).
        if !force {
            let queued = self.queue_missing("refresh missing");
            // Games without a review score are looked up again too (a miss otherwise waits a month:
            // review-scores.ts).
            if let Some(ratings) = &self.s.ratings {
                ratings.refresh_missing();
            }
            return Ok(RefreshMetadataResult { queued });
        }
        let all: Vec<String> = self.s.library.games().into_iter().map(|g| g.id).collect();
        let queued = self.s.metadata.enqueue(
            &all,
            EnqueueRequest {
                force: Some(force),
                retry_failed: Some(true),
                missing_art: None,
            },
        );
        self.s
            .log
            .info(format!("refresh all: {queued} game(s) queued"));
        // "Refresh all metadata" reads every IGDB review score again (otherwise kept as they are: review-scores.ts).
        if let Some(ratings) = &self.s.ratings {
            ratings.refresh_igdb(None);
        }
        Ok(RefreshMetadataResult { queued })
    }

    async fn search_metadata(
        &self,
        game_id: &str,
        query: &str,
    ) -> ApiResult<Vec<MetadataCandidate>> {
        Ok(self
            .s
            .metadata
            .search(id_schema(game_id)?, string_between("query", query, 0, 300)?)
            .await?)
    }

    async fn apply_metadata(
        &self,
        game_id: &str,
        candidate: MetadataCandidate,
    ) -> ApiResult<LibraryGame> {
        let id = id_schema(game_id)?;
        // `candidateSchema`: the fields a screen may send; the rest (zod stripped unknown keys) never reach the
        // service.
        let candidate = MetadataCandidate {
            by_id: None,
            alt_titles: None,
            platform_ids: None,
            ..candidate
        };
        let applied = self.s.metadata.apply(id, candidate).await?;
        // A match the user picked is the game's Refresh for its IGDB review score too (the old one may be of the
        // game it was wrongly matched to before).
        if let Some(ratings) = &self.s.ratings {
            ratings.refresh_igdb(Some(&[id.to_string()]));
        }
        Ok(library_game(&self.s.library.view(&applied)))
    }

    async fn get_achievements(&self, game_id: &str) -> ApiResult<Option<AchievementsInfo>> {
        let id = stream_id_schema(game_id)?;
        // A paired host's game: a ROM's RetroAchievements with this PC's own account when it is signed in and knows
        // the ROM; the host's list (its accounts) only when this PC cannot read it. None when this account found it
        // has none (its card shows none either); a failed read with this PC's counts on the card is an error, never
        // the host's.
        if adapters::is_remote_game_id(id) {
            return Ok(match self.s.achievements.get_remote(id).await? {
                RemoteRomRead::List { info } => Some(info),
                RemoteRomRead::None => None,
                RemoteRomRead::Host => self.s.streaming.achievements_for(id).await?,
            });
        }
        Ok(self.s.achievements.get(id_schema(id)?).await?)
    }

    async fn get_steam_screenshots(
        &self,
        game_id: &str,
    ) -> ApiResult<Option<Vec<SteamScreenshot>>> {
        Ok(self
            .s
            .steam_screenshots
            .for_game(id_schema(game_id)?)
            .await?)
    }

    async fn refresh_install_size(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        let game = self.s.install_sizes.refresh(id_schema(game_id)?).await?;
        Ok(game.map(|game| library_game(&self.s.library.view(&game))))
    }

    async fn refresh_live_players(&self, game_id: &str) -> ApiResult<Option<LibraryGame>> {
        let id = id_schema(game_id)?;
        self.s.metadata.refresh_live(id).await?;
        Ok(self
            .s
            .library
            .get_game_view(id)
            .map(|game| library_game(&game)))
    }

    async fn refresh_active_players(&self) -> ApiResult<()> {
        Ok(self.s.metadata.refresh_active_players().await?)
    }

    async fn refresh_hltb_times(&self) -> ApiResult<()> {
        Ok(self.s.metadata.refresh_hltb_times().await?)
    }

    async fn stop_hltb_times(&self) -> ApiResult<()> {
        self.s.metadata.stop_hltb_times();
        Ok(())
    }

    async fn set_custom_media(
        &self,
        game_id: &str,
        kind: CustomMediaKind,
        file_path: Option<&str>,
    ) -> ApiResult<LibraryGame> {
        let id = id_schema(game_id)?;
        // PORT-NOTE: zod took any MEDIA_KINDS entry; the typed API only has the four art kinds a user can set.
        let k =
            MediaKind::from_str(kind.as_str()).map_err(|_| anyhow!("kind: not a media kind"))?;
        let game = self.s.library.require_game(id)?;
        let Some(file_path) = file_path else {
            self.s.library.clear_custom_media(id, k)?;
            self.s.library.set_media(id, k, None);
            self.s.image_cache.remove(id, Some(k), true).await?;
            self.s.metadata.enqueue(
                &[id.to_string()],
                EnqueueRequest {
                    force: Some(true),
                    ..Default::default()
                },
            );
            let updated = self.s.library.require_game(id)?;
            return Ok(library_game(&self.s.library.view(&updated)));
        };
        let file = path_schema(file_path)?;
        // `custom-<kind>.<ext>`: a cover-lane download in flight for this game writes `<kind>.<ext>` and cannot
        // replace or delete the user's file (ARCHITECTURE.md §4.6 "Art pipeline").
        let url = self
            .s
            .image_cache
            .import_custom(id, k, file)
            .await
            .filter(|url| !url.is_empty());
        let Some(url) = url else {
            return Err(anyhow!(t_main("mainDialogs.imageUnreadable", None)).into());
        };
        let mut custom_media: IndexMap<MediaKind, String> =
            game.user.custom_media.clone().unwrap_or_default();
        custom_media.insert(k, file.to_string());
        self.s.library.update_game(
            id,
            GameUserPatch {
                user: Some(GameUserDataPatch {
                    custom_media: Some(Some(custom_media)),
                    ..Default::default()
                }),
                ..Default::default()
            },
            false,
        )?;
        self.s.library.set_media(id, k, Some(&url));
        let updated = self.s.library.require_game(id)?;
        Ok(library_game(&self.s.library.view(&updated)))
    }

    // --- settings --------------------------------------------------------------
    async fn get_settings(&self) -> ApiResult<Settings> {
        // Report reality, not the stored flag: the Run entry may be missing or stale (portable stub moved, user
        // removed it in Task Manager). Only meaningful for a packaged win32 build (ARCHITECTURE.md 4.7).
        let settings = self.s.settings.get();
        let launch_at_login = |real: bool| SettingsPatch {
            system: Some(SystemSettingsPatch {
                launch_at_login: Some(real),
                ..Default::default()
            }),
            ..Default::default()
        };
        if cfg!(target_os = "linux") && host().is_packaged() {
            let real = adapters::is_autostart_enabled().await;
            if real != settings.system.launch_at_login {
                return Ok(self.s.settings.update(launch_at_login(real)));
            }
        }
        if cfg!(windows) && host().is_packaged() {
            match host().get_login_item_settings(&LoginItemSettings {
                open_at_login: false,
                path: Some(login_item_path()),
                args: vec!["--autostart".to_string()],
            }) {
                Ok(real) => {
                    if real.open_at_login != settings.system.launch_at_login {
                        return Ok(self.s.settings.update(launch_at_login(real.open_at_login)));
                    }
                }
                Err(err) => self
                    .s
                    .log
                    .warn(format!("getLoginItemSettings failed: {err}")),
            }
        }
        Ok(settings)
    }

    async fn update_settings(&self, patch: SettingsPatch) -> ApiResult<Settings> {
        // Strict shape check before anything is persisted: wrong types, nulls, out-of-range numbers and unknown
        // keys (including `version`) are rejected instead of being deep-merged into settings.json.
        let mut parsed: SettingsPatch = parse_settings_patch(&serde_json::to_value(&patch)?)
            .map_err(|err| anyhow!(err.to_string()))?;
        stamp_igdb_change(&mut parsed, &self.s.settings.get(), now_ms());
        // The Emulation folder may not be put inside PlayOut's install or data folder (translated error).
        if let Some(emulation_dir) = parsed
            .library
            .as_ref()
            .and_then(|library| library.emulation_dir.as_ref())
        {
            if let Some(emulation_move) = &self.s.emulation_move {
                emulation_move.validate(emulation_dir.as_deref())?;
            }
        }
        let launch_at_login_given = parsed
            .system
            .as_ref()
            .is_some_and(|system| system.launch_at_login.is_some());
        let next = self.s.settings.update(parsed);
        if launch_at_login_given && cfg!(target_os = "linux") {
            // Linux: an XDG autostart entry (system/linux-autostart.ts).
            if let Err(err) = adapters::set_autostart(next.system.launch_at_login).await {
                self.s
                    .log
                    .warn(format!("autostart entry not written: {err}"));
            }
        } else if launch_at_login_given {
            // `path` is mandatory: the portable stub extracts to a temp folder, so the running executable alone
            // would leave a dead Run entry; the packaging points PORTABLE_EXECUTABLE_FILE at the real stub exe.
            if let Err(err) = host().set_login_item_settings(&LoginItemSettings {
                open_at_login: next.system.launch_at_login,
                path: Some(login_item_path()),
                args: vec!["--autostart".to_string()],
            }) {
                self.s
                    .log
                    .warn(format!("setLoginItemSettings failed: {err}"));
            }
        }
        Ok(next)
    }

    async fn test_credentials(
        &self,
        service: CredentialService,
        credentials: ServiceCredentials,
    ) -> ApiResult<CredentialCheck> {
        // PORT-NOTE: the credentials are checked against the service's schema as before; the typed value itself is
        // what is tested (zod's output was the same object, checked).
        let schema = CREDENTIAL_SCHEMAS
            .get(&service)
            .ok_or_else(|| anyhow!("service: not a credential service"))?;
        schema
            .parse(&serde_json::to_value(&credentials)?)
            .map_err(|err| anyhow!(err.to_string()))?;
        Ok(adapters::test_credentials(service, credentials).await?)
    }

    async fn get_igdb_login_status(&self) -> ApiResult<IgdbLoginStatus> {
        Ok(IgdbLoginStatus {
            rejected: adapters::igdb_login_rejected(&self.s.settings.get()),
        })
    }

    async fn get_retro_achievements_status(&self) -> ApiResult<RetroAchievementsStatus> {
        Ok(self.s.achievements.retro_status())
    }

    async fn sync_retro_achievements(&self) -> ApiResult<RetroAchievementsStatus> {
        Ok(self.s.achievements.sync_retro().await?)
    }

    // --- dialogs ---------------------------------------------------------------
    async fn choose_folder(&self, title: Option<&str>) -> ApiResult<Option<String>> {
        Ok(self
            .pick_one(
                self.win(),
                OpenDialogOptions {
                    title: Some(match title {
                        Some(title) => title.to_string(),
                        None => t_main("mainDialogs.chooseFolder", None),
                    }),
                    properties: vec![OpenDialogProperty::OpenDirectory],
                    ..Default::default()
                },
            )
            .await?)
    }

    async fn choose_file(&self, options: Option<ChooseFileOptions>) -> ApiResult<Option<String>> {
        let options = options.unwrap_or_default();
        let start = options
            .default_path
            .as_deref()
            .filter(|path| !path.is_empty())
            .and_then(|path| path_schema(path).ok());
        let mut default_path = None;
        if let Some(start) = start {
            if adapters::is_directory(Path::new(start)).await {
                default_path = Some(PathBuf::from(start));
            }
        }
        // A Linux program has no .exe to filter on (most have no extension at all): every file is offered.
        let offers_exe = options.filters.as_ref().is_some_and(|filters| {
            filters
                .iter()
                .any(|f| f.extensions.iter().any(|ext| ext == "exe"))
        });
        let filters: Vec<HostFileFilter> = if !cfg!(windows) && offers_exe {
            Vec::new()
        } else {
            options
                .filters
                .unwrap_or_default()
                .into_iter()
                .map(|f| HostFileFilter {
                    name: f.name,
                    extensions: f.extensions,
                })
                .collect()
        };
        Ok(self
            .pick_one(
                self.win(),
                OpenDialogOptions {
                    title: Some(
                        options
                            .title
                            .unwrap_or_else(|| t_main("mainDialogs.chooseFile", None)),
                    ),
                    default_path,
                    filters,
                    properties: vec![OpenDialogProperty::OpenFile],
                    ..Default::default()
                },
            )
            .await?)
    }

    // --- system ----------------------------------------------------------------
    async fn get_system_status(&self) -> ApiResult<SystemStatus> {
        Ok(self.s.system.status().await?)
    }

    async fn set_volume(&self, level: f64) -> ApiResult<()> {
        Ok(self
            .s
            .system
            .set_volume(number_between("level", level, 0.0, 100.0)?)
            .await?)
    }

    async fn set_muted(&self, muted: bool) -> ApiResult<()> {
        Ok(self.s.system.set_muted(muted).await?)
    }

    async fn set_brightness(&self, percent: f64) -> ApiResult<()> {
        Ok(self
            .s
            .system
            .set_brightness(number_between("percent", percent, 0.0, 100.0)?)
            .await?)
    }

    async fn set_power_mode(&self, mode: PowerMode) -> ApiResult<()> {
        Ok(self.s.system.set_power_mode(mode).await?)
    }

    async fn power_action(&self, action: PowerAction) -> ApiResult<()> {
        match action {
            PowerAction::Exit => {
                (self.s.exit_app)();
                Ok(())
            }
            PowerAction::Minimize => {
                self.s.window.minimize();
                Ok(())
            }
            action => Ok(self.s.system.power_action(action).await?),
        }
    }

    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> ApiResult<()> {
        Ok(self.s.system.open_windows_settings(page).await?)
    }

    async fn get_perf_sample(&self) -> ApiResult<PerfSample> {
        Ok(self.s.system.perf().await?)
    }

    // --- app / window ----------------------------------------------------------
    async fn get_app_info(&self) -> ApiResult<AppInfo> {
        let host = host();
        Ok(AppInfo {
            name: "PlayOut".to_string(),
            version: host.version(),
            user_data_path: path_text(&host.user_data_dir()),
            documents_path: path_text(&host.path(PathName::Documents)),
            is_packaged: host.is_packaged(),
            platform: node_platform().to_string(),
        })
    }

    async fn set_fullscreen(&self, fullscreen: bool) -> ApiResult<()> {
        self.s.window.set_fullscreen(fullscreen);
        Ok(())
    }

    async fn is_fullscreen(&self) -> ApiResult<bool> {
        Ok(self.s.window.is_fullscreen())
    }

    async fn open_external(&self, url: &str) -> ApiResult<()> {
        // `z.string().url()`: checked, and handed on, without the white space around it.
        let url = js_trim(url);
        if url::Url::parse(url).is_err() {
            return Err(anyhow!("url: not a URL").into());
        }
        if !EXTERNAL_URL.is_match(url) {
            return Err(anyhow!(t_main("mainDialogs.refusedUrl", None)).into());
        }
        Ok(host().open_external(url).await?)
    }

    async fn open_web_viewer(&self, kind: SteamLinkKind, app_id: i64) -> ApiResult<WebViewerState> {
        if app_id <= 0 {
            return Err(anyhow!("appId: must be greater than 0").into());
        }
        if app_id >= 1_i64 << 31 {
            return Err(anyhow!("appId: must be less than 2147483648").into());
        }
        Ok(self.s.web_viewer.open(kind, app_id).await?)
    }

    async fn close_web_viewer(&self) -> ApiResult<()> {
        self.s.web_viewer.close();
        Ok(())
    }

    async fn steam_workshop_check(&self, game_id: &str) -> ApiResult<Option<bool>> {
        let id = id_schema(game_id)?;
        Ok(match &self.s.steam_tags {
            Some(steam_tags) => steam_tags.check_workshop(id).await?,
            None => None,
        })
    }

    async fn web_viewer_action(&self, action: WebViewerAction) -> ApiResult<()> {
        Ok(self.s.web_viewer.action(action).await?)
    }

    async fn scroll_web_viewer(&self, delta_y: f64) -> ApiResult<()> {
        if !delta_y.is_finite() {
            return Err(anyhow!("deltaY: must be a finite number").into());
        }
        Ok(self.s.web_viewer.scroll(delta_y).await?)
    }

    async fn set_web_viewer_bounds(&self, bounds: WebViewerBounds) -> ApiResult<()> {
        number_between("x", bounds.x, 0.0, 100_000.0)?;
        number_between("y", bounds.y, 0.0, 100_000.0)?;
        number_between("width", bounds.width, 0.0, 100_000.0)?;
        number_between("height", bounds.height, 0.0, 100_000.0)?;
        self.s.web_viewer.set_bounds(bounds);
        Ok(())
    }

    async fn set_web_viewer_visible(&self, visible: bool) -> ApiResult<()> {
        self.s.web_viewer.set_visible(visible);
        Ok(())
    }

    async fn open_path(&self, path: &str) -> ApiResult<()> {
        Ok(host().open_path(Path::new(path_schema(path)?)).await?)
    }

    async fn show_item_in_folder(&self, path: &str) -> ApiResult<()> {
        host().show_item_in_folder(Path::new(path_schema(path)?));
        Ok(())
    }

    async fn open_folders(
        &self,
        paths: &[String],
        options: Option<OpenFoldersOptions>,
    ) -> ApiResult<OpenFoldersResult> {
        at_most("paths", paths, 10)?;
        for path in paths {
            path_schema(path)?;
        }
        let mut list: Vec<String> = paths.to_vec();
        // Filters > Recompilations: the Recompilations folder (where every recompilation is installed) comes first.
        if options.and_then(|options| options.recompilations) == Some(true) {
            list.insert(0, path_text(&self.s.recomp.install_root().await?));
        }
        let mut opened = Vec::new();
        let mut missing = Vec::new();
        for path in list {
            // Only folders that exist (a system with no folder in the ROMs folder yet, a library drive unplugged).
            let is_dir = adapters::is_directory(Path::new(&path)).await;
            if !is_dir || host().open_path(Path::new(&path)).await.is_err() {
                missing.push(path);
            } else {
                opened.push(path);
            }
        }
        Ok(OpenFoldersResult { opened, missing })
    }

    async fn show_touch_keyboard(&self) -> ApiResult<()> {
        (self.s.show_touch_keyboard)().await;
        Ok(())
    }

    // --- updates -----------------------------------------------------------------
    async fn get_update_status(&self) -> ApiResult<UpdateStatus> {
        Ok(self.s.updates.status())
    }

    async fn check_for_updates(&self) -> ApiResult<UpdateStatus> {
        Ok(self.s.updates.check().await?)
    }

    async fn download_update(&self) -> ApiResult<UpdateStatus> {
        Ok(self.s.updates.download().await?)
    }

    async fn install_update(&self) -> ApiResult<UpdateStatus> {
        if self.s.launcher.running().is_some() {
            return Err(anyhow!(t_main("mainDialogs.update.closeGame", None)).into());
        }
        Ok(self.s.updates.install()?)
    }

    // --- PeerParty (main/peerparty) -----------------------------------------
    async fn peer_party_status(&self, game_id: &str) -> ApiResult<PeerPartyStatus> {
        Ok(self.s.peer_party.status(id_schema(game_id)?).await?)
    }

    async fn play_with_peer_party(
        &self,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> ApiResult<LaunchResult> {
        let id = id_schema(game_id)?;
        // `peerPartyPlaySchema`.
        let play = options.unwrap_or(PeerPartyPlayOptions {
            mode: PeerPartyMode::Lan,
            pads: None,
        });
        if let Some(pads) = play.pads {
            int_between("pads", pads as f64, 0.0, 64.0)?;
        }
        // An upgrade may be rewriting the game's files: PeerParty waits until it ends, like Play.
        if self.s.upgrades.is_busy_for(id) {
            return Err(anyhow!(upgrade_running_message(&main_translator())).into());
        }
        Ok(self.s.peer_party.play(id, play).await?)
    }

    async fn peer_party_compatible(&self) -> ApiResult<PeerPartyCompatible> {
        Ok(self.s.peer_party.compatible().await?)
    }

    async fn peer_party_session(&self) -> ApiResult<Option<PeerPartySession>> {
        Ok(self.s.peer_party.session())
    }

    async fn peer_party_offline_status(&self) -> ApiResult<OfflineModeStatus> {
        Ok(self.s.peer_party.offline_status().await?)
    }

    async fn peer_party_offline_refresh(&self) -> ApiResult<OfflineModeStatus> {
        Ok(self.s.peer_party.refresh_offline_forced().await?)
    }

    async fn peer_party_overlay(&self) -> ApiResult<PeerPartyOverlayStatus> {
        Ok(self.s.peer_party_overlay.status().await?)
    }

    async fn peer_party_invite(&self) -> ApiResult<PeerPartyInviteResult> {
        Ok(self.s.peer_party_overlay.invite().await?)
    }

    // --- convert ---------------------------------------------------------------
    async fn get_convert_status(&self) -> ApiResult<ConvertStatus> {
        Ok(self.s.convert.status().await?)
    }

    async fn check_convert(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<ConvertMissing>> {
        check_convert_direction(&request.platform_id, &request.pair_id)?;
        Ok(self.s.convert.check(&request).await?)
    }

    async fn choose_convert_paths(
        &self,
        request: ConvertDirectionRequest,
    ) -> ApiResult<Vec<String>> {
        check_convert_direction(&request.platform_id, &request.pair_id)?;
        let pair = convert_pair(&request.platform_id, &request.pair_id);
        let Some(formats) = pair.and_then(|pair| direction_formats(pair, request.reversed)) else {
            return Ok(Vec::new());
        };
        let from = formats.from;
        let vars = translate_vars! { "format" => from.label.as_str() };
        let options = if from.is_folder() {
            OpenDialogOptions {
                title: Some(t_main("mainDialogs.convert.chooseFolders", Some(&vars))),
                properties: vec![
                    OpenDialogProperty::OpenDirectory,
                    OpenDialogProperty::MultiSelections,
                ],
                ..Default::default()
            }
        } else {
            OpenDialogOptions {
                title: Some(t_main("mainDialogs.convert.chooseFiles", Some(&vars))),
                properties: vec![
                    OpenDialogProperty::OpenFile,
                    OpenDialogProperty::MultiSelections,
                ],
                filters: vec![HostFileFilter {
                    name: from.label.clone(),
                    // The extensions without their dot (`e.slice(1)`).
                    extensions: from
                        .exts
                        .iter()
                        .map(|ext| ext.chars().skip(1).collect())
                        .collect(),
                }],
                ..Default::default()
            }
        };
        let picked = show_open_dialog(self.win().as_ref(), options).await?;
        if picked.canceled {
            return Ok(Vec::new());
        }
        Ok(picked
            .file_paths
            .iter()
            .map(|path| path_text(path))
            .collect())
    }

    async fn start_convert(&self, request: ConvertRequest) -> ApiResult<ConvertStatus> {
        check_convert_direction(&request.platform_id, &request.pair_id)?;
        if request.paths.is_empty() {
            return Err(anyhow!("paths: at least 1 entry").into());
        }
        at_most("paths", &request.paths, 5000)?;
        for path in &request.paths {
            path_schema(path)?;
        }
        self.not_while_moving()?;
        Ok(self.s.convert.start(request).await?)
    }

    async fn stop_convert(&self) -> ApiResult<()> {
        // Not waited for (`void s.convert.stop()`).
        let convert = self.s.convert.clone();
        start_detached(
            async move {
                convert.stop().await;
                Ok(())
            },
            |_| {},
        )
        .await;
        Ok(())
    }

    async fn open_convert_place(&self, need: ConvertNeed) -> ApiResult<()> {
        let folder = self.s.convert.place_folder(need).await?;
        Ok(host().open_path(&folder).await?)
    }

    // --- recompilations (main/recomp) ---------------------------------------
    async fn get_game_recomps(&self, game_id: &str) -> ApiResult<Option<GameRecomps>> {
        Ok(self.s.recomp.get_game_recomps(id_schema(game_id)?).await?)
    }

    async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .set_preferred_recomp(id_schema(game_id)?, recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.not_while_moving()?;
        Ok(self
            .s
            .recomp
            .install_recomp(
                recomp_id_schema(recomp_id)?,
                tag.map(recomp_tag_schema).transpose()?,
            )
            .await?)
    }

    async fn update_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        self.not_while_moving()?;
        Ok(self
            .s
            .recomp
            .update_recomp(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> ApiResult<()> {
        self.not_while_moving()?;
        Ok(self
            .s
            .recomp
            .set_recomp_version(
                recomp_id_schema(recomp_id)?,
                tag.map(recomp_tag_schema).transpose()?,
            )
            .await?)
    }

    async fn update_all_recomps(&self) -> ApiResult<()> {
        self.not_while_moving()?;
        Ok(self.s.recomp.update_all_recomps().await?)
    }

    async fn check_recomp_updates(&self) -> ApiResult<IndexMap<String, String>> {
        Ok(self.s.recomp.check_recomp_updates().await?)
    }

    async fn uninstall_recomp(&self, recomp_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .uninstall_recomp(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> ApiResult<RecompLaunchResult> {
        self.not_while_moving()?;
        Ok(self
            .s
            .recomp
            .launch_recomp(
                id_schema(game_id)?,
                recomp_id.map(recomp_id_schema).transpose()?,
            )
            .await?)
    }

    async fn get_recomp_releases(&self, recomp_id: &str) -> ApiResult<Vec<RecompRelease>> {
        Ok(self
            .s
            .recomp
            .get_recomp_releases(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn get_recomp_readme(&self, recomp_id: &str) -> ApiResult<String> {
        Ok(self
            .s
            .recomp
            .get_recomp_readme(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> ApiResult<Vec<GameFileState>> {
        Ok(self
            .s
            .recomp
            .pick_recomp_game_file(
                id_schema(game_id)?,
                recomp_id_schema(recomp_id)?,
                recomp_need_schema(need_id)?,
            )
            .await?)
    }

    async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<GameFileState>> {
        Ok(self
            .s
            .recomp
            .set_recomp_game_file(
                id_schema(game_id)?,
                recomp_id_schema(recomp_id)?,
                recomp_need_schema(need_id)?,
                path.map(path_schema).transpose()?,
            )
            .await?)
    }

    async fn list_recomp_executables(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        Ok(self
            .s
            .recomp
            .list_recomp_executables(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<RecompExecutables> {
        // Checked again in main (recomp/executables.ts): an existing .exe file.
        Ok(self
            .s
            .recomp
            .set_recomp_executable(
                recomp_id_schema(recomp_id)?,
                path.map(path_schema).transpose()?,
            )
            .await?)
    }

    async fn pick_recomp_executable(&self, recomp_id: &str) -> ApiResult<RecompExecutables> {
        Ok(self
            .s
            .recomp
            .pick_recomp_executable(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn get_recomp_settings(&self) -> ApiResult<RecompSettingsView> {
        Ok(self.s.recomp.get_recomp_settings().await?)
    }

    async fn browse_recomps(&self) -> ApiResult<RecompBrowseView> {
        Ok(self.s.recomp.browse_recomps().await?)
    }

    async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .set_recomp_favorite(recomp_id_schema(recomp_id)?, favorite)
            .await?)
    }

    async fn add_recomp_to_library(&self, recomp_id: &str) -> ApiResult<String> {
        Ok(self
            .s
            .recomp
            .add_recomp_to_library(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn check_recomp_repo(&self, url: &str) -> ApiResult<RecompRepoCheck> {
        Ok(self
            .s
            .recomp
            .check_recomp_repo(string_between("url", url, 0, 2048)?)
            .await?)
    }

    async fn add_recomp(&self, input: RecompAddInput) -> ApiResult<AddRecompResult> {
        string_between("id", &input.id, 0, 160)?;
        if !ADDED_RECOMP_ID.is_match(&input.id) {
            return Err(anyhow!("id: not a GitHub repository id").into());
        }
        string_between("game", &input.game, 0, 400)?;
        string_between("systemId", &input.system_id, 0, 30)?;
        Ok(self.s.recomp.add_recomp(input).await?)
    }

    async fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .remove_added_recomp(recomp_id_schema(recomp_id)?, uninstall)
            .await?)
    }

    async fn read_recomp_clipboard(&self) -> ApiResult<String> {
        Ok(self.s.recomp.read_recomp_clipboard().await?)
    }

    async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> ApiResult<Option<RecompImportScan>> {
        if let Some(paths) = paths {
            at_most("paths", paths, 64)?;
            for path in paths {
                path_schema(path)?;
            }
        }
        Ok(self.s.recomp.scan_recomp_import(paths).await?)
    }

    async fn import_recomps(&self, items: &[RecompImportRequest]) -> ApiResult<RecompImportResult> {
        self.not_while_moving()?;
        at_most("items", items, 1000)?;
        for item in items {
            path_schema(&item.folder)?;
            recomp_id_schema(&item.recomp_id)?;
        }
        Ok(self.s.recomp.import_recomps(items).await?)
    }

    async fn cancel_recomp_import(&self) -> ApiResult<()> {
        Ok(self.s.recomp.cancel_recomp_import().await?)
    }

    async fn refresh_recomp_catalog(&self) -> ApiResult<RecompCatalogStatus> {
        Ok(self.s.recomp.refresh_recomp_catalog().await?)
    }

    async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .set_recomp_auto_update(recomp_id_schema(recomp_id)?, on)
            .await?)
    }

    async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> ApiResult<Vec<String>> {
        let recomp_id = recomp_id_schema(recomp_id)?;
        if let Some(paths) = paths {
            at_most("paths", paths, 64)?;
            for path in paths {
                path_schema(path)?;
            }
        }
        Ok(self
            .s
            .recomp
            .set_recomp_save_paths(recomp_id, paths)
            .await?)
    }

    async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> ApiResult<Vec<String>> {
        Ok(self
            .s
            .recomp
            .add_recomp_save_folder(
                recomp_id_schema(recomp_id)?,
                path.map(path_schema).transpose()?,
            )
            .await?)
    }

    async fn get_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        Ok(self
            .s
            .recomp
            .get_recomp_saves(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn find_recomp_save_folders(&self, recomp_id: &str) -> ApiResult<RecompSaves> {
        Ok(self
            .s
            .recomp
            .find_recomp_save_folders(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .set_recomp_cloud(recomp_id_schema(recomp_id)?, enabled)
            .await?)
    }

    async fn sync_recomp_saves(&self, recomp_id: &str) -> ApiResult<RecompCloudState> {
        self.not_while_moving()?;
        Ok(self
            .s
            .recomp
            .sync_recomp_saves(recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<RecompCloudState> {
        Ok(self
            .s
            .recomp
            .resolve_recomp_conflict(recomp_id_schema(recomp_id)?, keep)
            .await?)
    }

    // --- PC saves (main/pc-saves) ---------------------------------------------
    async fn get_pc_saves(&self, game_id: &str) -> ApiResult<Option<PcSaveView>> {
        Ok(self.s.pc_saves.view(id_schema(game_id)?).await?)
    }

    async fn inspect_pc_save_folder(
        &self,
        game_id: &str,
        path: &str,
    ) -> ApiResult<PcSaveFolderCheck> {
        Ok(self
            .s
            .pc_saves
            .inspect(id_schema(game_id)?, path_schema(path)?)
            .await?)
    }

    async fn set_pc_save_folder(&self, game_id: &str, path: Option<&str>) -> ApiResult<PcSaveView> {
        let folder = path.map(path_schema).transpose()?;
        // Clear stays allowed; a folder chosen mid-move would be checked against the Emulation folder being left.
        if folder.is_some() {
            self.not_while_moving()?;
        }
        Ok(self
            .s
            .pc_saves
            .set_folder(id_schema(game_id)?, folder)
            .await?)
    }

    async fn sync_pc_saves(&self, game_id: &str) -> ApiResult<PcSaveView> {
        self.not_while_moving()?;
        Ok(self.s.pc_saves.sync_now(id_schema(game_id)?).await?)
    }

    async fn resolve_pc_save_conflict(
        &self,
        game_id: &str,
        keep: SaveConflictKeep,
    ) -> ApiResult<PcSaveView> {
        self.not_while_moving()?;
        Ok(self.s.pc_saves.resolve(id_schema(game_id)?, keep).await?)
    }

    async fn answer_pc_save_copy(&self, game_id: &str, use_: bool) -> ApiResult<PcSaveView> {
        self.not_while_moving()?;
        Ok(self
            .s
            .pc_saves
            .answer_copy(id_schema(game_id)?, use_)
            .await?)
    }

    async fn open_recomp_folder(&self, recomp_id: &str, which: RecompFolderKind) -> ApiResult<()> {
        Ok(self
            .s
            .recomp
            .open_recomp_folder(recomp_id_schema(recomp_id)?, which)
            .await?)
    }

    async fn get_recomp_image_offers(&self) -> ApiResult<Vec<RecompImageOffer>> {
        Ok(self.s.recomp.get_recomp_image_offers().await?)
    }

    async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        Ok(self
            .s
            .recomp
            .answer_recomp_image_offer(string_between("key", key, 1, 4000)?, answer)
            .await?)
    }

    async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> ApiResult<RecompImageOffer> {
        Ok(self
            .s
            .recomp
            .ask_recomp_image_delete(id_schema(game_id)?, recomp_id_schema(recomp_id)?)
            .await?)
    }

    async fn get_recomp_held_images(&self) -> ApiResult<Vec<RecompHeldImage>> {
        Ok(self.s.recomp.get_recomp_held_images().await?)
    }

    async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> ApiResult<RecompAnswerResult> {
        if !HOLD_ID.is_match(hold_id) {
            return Err(anyhow!("holdId: not a hold id").into());
        }
        Ok(self
            .s
            .recomp
            .answer_recomp_held_image(hold_id, answer)
            .await?)
    }

    // --- VR mods (main/vr-mods) ------------------------------------------------
    async fn get_vr_mods(&self) -> ApiResult<VrModsView> {
        Ok(self.s.vr_mods.get_vr_mods().await?)
    }

    async fn get_vr_mod_releases(&self, mod_id: &str) -> ApiResult<Vec<VrModRelease>> {
        Ok(self
            .s
            .vr_mods
            .get_vr_mod_releases(vr_mod_id_schema(mod_id)?)
            .await?)
    }

    async fn get_vr_mod_readme(&self, mod_id: &str) -> ApiResult<String> {
        Ok(self
            .s
            .vr_mods
            .get_vr_mod_readme(vr_mod_id_schema(mod_id)?)
            .await?)
    }

    async fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> ApiResult<()> {
        Ok(self
            .s
            .vr_mods
            .download_vr_mod(
                vr_mod_id_schema(mod_id)?,
                tag.map(recomp_tag_schema).transpose()?,
            )
            .await?)
    }

    async fn update_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .vr_mods
            .update_vr_mod(vr_mod_id_schema(mod_id)?)
            .await?)
    }

    async fn check_vr_mod_updates(&self) -> ApiResult<IndexMap<String, String>> {
        Ok(self.s.vr_mods.check_vr_mod_updates().await?)
    }

    async fn remove_vr_mod(&self, mod_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .vr_mods
            .remove_vr_mod(vr_mod_id_schema(mod_id)?)
            .await?)
    }

    async fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> ApiResult<()> {
        Ok(self
            .s
            .vr_mods
            .open_vr_mod_folder(mod_id.map(vr_mod_id_schema).transpose()?)
            .await?)
    }

    // --- streaming (ARCHITECTURE.md §4.13) ----------------------------------
    async fn get_streaming_status(&self) -> ApiResult<StreamingStatus> {
        Ok(self.s.streaming.status().await?)
    }

    async fn start_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        Ok(self.s.streaming.start_pairing().await?)
    }

    async fn cancel_streaming_pairing(&self) -> ApiResult<StreamingStatus> {
        Ok(self.s.streaming.cancel_pairing().await?)
    }

    async fn remove_streaming_client(&self, client_id: &str) -> ApiResult<StreamingStatus> {
        Ok(self
            .s
            .streaming
            .remove_client(stream_id_schema(client_id)?)
            .await?)
    }

    async fn find_streaming_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        Ok(self.s.streaming.find_hosts().await?)
    }

    async fn first_start_hosts(&self) -> ApiResult<Vec<DiscoveredHost>> {
        Ok(self.s.streaming.first_start_hosts().await?)
    }

    async fn set_park_hold(&self, hold: bool) -> ApiResult<()> {
        if let Some(park) = &self.s.window_park {
            (park.set_hold)(hold);
        }
        Ok(())
    }

    async fn set_park_resume_state(&self, state: ParkResumeState) -> ApiResult<()> {
        if let Some(park) = &self.s.window_park {
            check_park_resume(&state)?;
            (park.set_resume_state)(state);
        }
        Ok(())
    }

    async fn take_park_resume_state(&self) -> ApiResult<Option<ParkResumeState>> {
        Ok(match &self.s.window_park {
            Some(park) => (park.take_resume_state)(),
            None => None,
        })
    }

    async fn take_parked_notices(&self) -> ApiResult<Vec<ParkedNotice>> {
        Ok(match &self.s.window_park {
            Some(park) => (park.take_notices)(),
            None => Vec::new(),
        })
    }

    async fn pair_streaming_host(&self, address: &str, pin: &str) -> ApiResult<PairedHost> {
        let address = address_schema(address)?;
        Ok(self
            .s
            .streaming
            .pair_host(&address, pin_schema(pin)?)
            .await?)
    }

    async fn remove_streaming_host(&self, host_id: &str) -> ApiResult<StreamingStatus> {
        Ok(self
            .s
            .streaming
            .remove_host(stream_id_schema(host_id)?)
            .await?)
    }

    async fn set_streaming_host_address(
        &self,
        host_id: &str,
        address: Option<&str>,
    ) -> ApiResult<StreamingStatus> {
        let host_id = stream_id_schema(host_id)?;
        let address = address.map(address_schema).transpose()?;
        Ok(self
            .s
            .streaming
            .set_host_address(host_id, address.as_deref())
            .await?)
    }

    async fn get_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        Ok(screen_remote_library(
            &self.s.streaming.remote_library().await?,
        ))
    }

    async fn refresh_remote_library(&self) -> ApiResult<ScreenRemoteLibrary> {
        Ok(screen_remote_library(
            &self.s.streaming.refresh_remote_library().await?,
        ))
    }

    async fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> ApiResult<()> {
        Ok(self
            .s
            .streaming
            .stream_game(
                stream_id_schema(game_id)?,
                host_id.map(stream_id_schema).transpose()?,
            )
            .await?)
    }

    async fn stop_stream(&self) -> ApiResult<()> {
        Ok(self.s.streaming.stop_stream().await?)
    }

    async fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> ApiResult<()> {
        Ok(self
            .s
            .streaming
            .set_remote_favorite(stream_id_schema(game_id)?, favorite)
            .await?)
    }

    async fn download_remote_rom(&self, game_id: &str) -> ApiResult<()> {
        self.not_while_moving()?;
        Ok(self
            .s
            .streaming
            .download_remote_rom(stream_id_schema(game_id)?)
            .await?)
    }

    async fn cancel_remote_rom_download(&self, game_id: &str) -> ApiResult<()> {
        Ok(self
            .s
            .streaming
            .cancel_remote_rom_download(stream_id_schema(game_id)?)
            .await?)
    }

    // --- home button and overlay --------------------------------------------------
    async fn get_home_button_status(&self) -> ApiResult<HomeButtonStatus> {
        Ok(self.s.overlay.home_status())
    }

    async fn start_combo_capture(&self) -> ApiResult<()> {
        self.s.overlay.start_capture();
        Ok(())
    }

    async fn stop_combo_capture(&self) -> ApiResult<()> {
        self.s.overlay.stop_capture();
        Ok(())
    }

    async fn open_overlay(&self) -> ApiResult<()> {
        Ok(self.s.overlay.open().await?)
    }

    async fn close_overlay(&self) -> ApiResult<()> {
        Ok(self.s.overlay.close().await?)
    }

    async fn get_overlay_state(&self) -> ApiResult<OverlayState> {
        Ok(self.s.overlay.overlay_state())
    }

    async fn show_play_out(&self) -> ApiResult<()> {
        Ok(self.s.overlay.show_play_out().await?)
    }

    async fn quit_running_game(&self) -> ApiResult<bool> {
        Ok(self.s.overlay.quit_running_game().await?)
    }

    async fn get_performance_status(&self) -> ApiResult<PerformanceStatus> {
        Ok(self.s.overlay.performance_refresh().await?)
    }

    async fn apply_power_profile(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> ApiResult<PerformanceStatus> {
        let game = match for_game {
            None => None,
            Some(None) => Some(None),
            Some(Some(id)) => Some(Some(id_schema(id)?)),
        };
        let target_fps = options.and_then(|options| options.target_fps);
        if let Some(fps) = target_fps {
            int_between(
                "targetFps",
                f64::from(fps),
                DYNAMIC_FPS.min as f64,
                DYNAMIC_FPS.max as f64,
            )?;
        }
        Ok(self
            .s
            .overlay
            .apply_power_profile(profile.profile().copied(), game, target_fps)
            .await?)
    }

    async fn install_power_helper(&self) -> ApiResult<PerformanceStatus> {
        Ok(self.s.overlay.performance_install_helper().await?)
    }

    async fn remove_power_helper(&self) -> ApiResult<PerformanceStatus> {
        Ok(self.s.overlay.remove_power_helper().await?)
    }

    async fn get_memory_status(&self) -> ApiResult<MemoryStatus> {
        Ok(self.s.overlay.memory_status())
    }

    async fn get_controller_wake_status(&self) -> ApiResult<ControllerWakeStatus> {
        Ok(self.s.controller_wake.status().await?)
    }

    // Takes no arguments: what is trimmed is decided in main (performance/memory/exclusions.ts), never by the
    // caller.
    async fn free_memory_now(&self) -> ApiResult<MemoryStatus> {
        Ok(self.s.overlay.memory_free_now().await?)
    }

    async fn get_display_status(&self) -> ApiResult<Option<DisplayStatus>> {
        Ok(self.s.overlay.display().await?)
    }

    async fn set_display_mode(&self, mode: DisplayMode) -> ApiResult<Option<DisplayStatus>> {
        int_between("width", mode.width as f64, 320.0, 16384.0)?;
        int_between("height", mode.height as f64, 200.0, 16384.0)?;
        int_between("hz", mode.hz, 2.0, 1000.0)?;
        Ok(self.s.overlay.set_display_mode(mode).await?)
    }

    async fn get_overlay_extras(&self) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.s.overlay.extras_status().await?)
    }

    async fn get_live_stats(&self) -> ApiResult<LiveStats> {
        Ok(self.s.overlay.extras_live_stats().await?)
    }

    async fn set_frame_limit(&self, fps: u32) -> ApiResult<OverlayExtrasStatus> {
        int_between("fps", f64::from(fps), 0.0, FRAME_LIMIT_MAX as f64)?;
        Ok(self.s.overlay.extras_set_frame_limit(fps).await?)
    }

    async fn set_frame_limit_sync(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.s.overlay.extras_set_sync(enabled).await?)
    }

    async fn set_perf_overlay_level(
        &self,
        level: PerfOverlayLevel,
    ) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.s.overlay.extras_set_perf_overlay(level).await?)
    }

    async fn set_auto_hdr(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.s.overlay.extras_set_auto_hdr(enabled).await?)
    }

    async fn set_cpu_boost(&self, enabled: bool) -> ApiResult<OverlayExtrasStatus> {
        Ok(self.s.overlay.extras_set_cpu_boost(enabled).await?)
    }

    async fn get_intel_graphics(&self) -> ApiResult<IntelGraphicsStatus> {
        Ok(self.s.overlay.intel_status().await?)
    }

    async fn set_endurance_gaming(&self, value: &str) -> ApiResult<IntelGraphicsStatus> {
        Ok(self
            .s
            .overlay
            .intel_set_endurance_gaming(string_between("value", value, 1, 64)?)
            .await?)
    }

    async fn get_media_session(&self) -> ApiResult<Option<MediaSession>> {
        Ok(self.s.overlay.media_session().await?)
    }

    async fn media_control(&self, action: MediaAction) -> ApiResult<Option<MediaSession>> {
        Ok(self.s.overlay.media_control(action).await?)
    }

    async fn get_music_library(&self) -> ApiResult<MusicLibrary> {
        Ok(self.s.overlay.music_library().await?)
    }

    async fn choose_music_folder(&self) -> ApiResult<Option<String>> {
        let owner = if self.s.overlay.overlay_state().open {
            self.s.overlay.overlay_window().or_else(|| self.win())
        } else {
            self.win()
        };
        Ok(self
            .pick_one(
                owner,
                OpenDialogOptions {
                    title: Some(t_main("mainDialogs.music.chooseFolder", None)),
                    properties: vec![OpenDialogProperty::OpenDirectory],
                    ..Default::default()
                },
            )
            .await?)
    }

    async fn get_steam_friends(
        &self,
        options: Option<GetSteamFriendsOptions>,
    ) -> ApiResult<SteamFriendsStatus> {
        Ok(self.s.friends.list(options).await?)
    }

    // A SteamID64 only: the URI is built in main (steam://friends/message/<id>), never taken from the renderer.
    async fn message_steam_friend(&self, steam_id: &str) -> ApiResult<()> {
        if !STEAM_ID64.is_match(steam_id) {
            return Err(anyhow!("steamId: not a SteamID64").into());
        }
        Ok(self.s.friends.message(steam_id).await?)
    }

    // PORT-NOTE: `on` was the preload's (the handlers had every method but it): a screen in this process listens to
    // the event bus directly.
    fn on(&self, listener: EventListener) -> Unsubscribe {
        self.s.events.on_any(listener)
    }
}

/// `process.platform`, as the screens compare it.
fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// What a test builds the handlers over: every service unfaked (a call panics with the method's name), to be
/// replaced field by field with the test's fakes, as the TS tests passed an object holding only what they used.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// A service no test faked: every method panics (see `seam!`).
    pub(crate) struct Unfaked;

    /// The handlers' services, all unfaked, with a real event bus and a silent log.
    pub(crate) fn unfaked_services() -> AppServices {
        AppServices {
            emulation_move: None,
            settings: Arc::new(Unfaked),
            library: Arc::new(Unfaked),
            providers: Arc::new(Unfaked),
            scan: Arc::new(Unfaked),
            emulation: Arc::new(Unfaked),
            emulator_setup: Arc::new(Unfaked),
            launcher: Arc::new(Unfaked),
            metadata: Arc::new(Unfaked),
            image_cache: Arc::new(Unfaked),
            steam_screenshots: Arc::new(Unfaked),
            system: Arc::new(Unfaked),
            accounts: Arc::new(Unfaked),
            achievements: Arc::new(Unfaked),
            install_sizes: Arc::new(Unfaked),
            installs: Arc::new(Unfaked),
            updates: Arc::new(Unfaked),
            peer_party: Arc::new(Unfaked),
            peer_party_overlay: Arc::new(Unfaked),
            convert: Arc::new(Unfaked),
            recomp: Arc::new(Unfaked),
            pc_saves: Arc::new(Unfaked),
            vr_mods: Arc::new(Unfaked),
            streaming: Arc::new(Unfaked),
            local_delete: Arc::new(Unfaked),
            steam_dlc: Arc::new(Unfaked),
            upgrades: Arc::new(Unfaked),
            storage_drives: Arc::new(|| -> BoxFuture<'static, Vec<StorageDrive>> {
                Box::pin(async { Vec::new() })
            }),
            ps3_updates: Arc::new(Unfaked),
            metadata_cloud: Arc::new(Unfaked),
            controller_wake: Arc::new(Unfaked),
            overlay: Arc::new(Unfaked),
            friends: Arc::new(Unfaked),
            web_viewer: Arc::new(Unfaked),
            steam_tags: None,
            ratings: None,
            events: Arc::new(EventBus::new(None)),
            log: Logger::silent(),
            window: Arc::new(Unfaked),
            exit_app: Arc::new(|| {}),
            window_park: None,
            show_touch_keyboard: Arc::new(|| -> BoxFuture<'static, ()> { Box::pin(async {}) }),
        }
    }

    /// A library game from JSON (Game has no default), with the fields every game needs filled in.
    pub(crate) fn game(overrides: serde_json::Value) -> Game {
        let mut base = serde_json::json!({
            "id": "g1",
            "source": "manual",
            "externalId": "x1",
            "platformId": "pc",
            "title": "Game",
            "sortTitle": "game",
            "installed": true,
            "launch": { "kind": "exec", "file": "C:\\Games\\g\\g.exe", "args": [] },
            "tracking": { "mode": "none" },
            "favorite": false,
            "hidden": false,
            "addedAt": "2024-01-01T00:00:00.000Z",
            "playCount": 0,
            "playtimeMinutes": 0,
            "media": {},
            "metadata": {},
            "metadataStatus": "none",
            "user": {}
        });
        if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
            for (key, value) in overrides {
                base.insert(key.clone(), value.clone());
            }
        }
        serde_json::from_value(base).expect("a test game")
    }

    /// The message of a handler's error.
    pub(crate) fn message<T>(result: ApiResult<T>) -> String {
        match result {
            Ok(_) => panic!("the call was expected to fail"),
            Err(err) => err.to_string(),
        }
    }

    /// What a fake was called with, one line per call (`vi.fn().mock.calls`).
    #[derive(Clone, Default)]
    pub(crate) struct Calls(Arc<parking_lot::Mutex<Vec<String>>>);

    impl Calls {
        pub(crate) fn push(&self, call: impl Into<String>) {
            self.0.lock().push(call.into());
        }

        pub(crate) fn all(&self) -> Vec<String> {
            self.0.lock().clone()
        }

        pub(crate) fn len(&self) -> usize {
            self.0.lock().len()
        }

        pub(crate) fn is_empty(&self) -> bool {
            self.0.lock().is_empty()
        }

        /// The calls whose line starts with `name`.
        pub(crate) fn of(&self, name: &str) -> Vec<String> {
            self.0
                .lock()
                .iter()
                .filter(|call| call.split(' ').next() == Some(name))
                .cloned()
                .collect()
        }
    }

    /// A fake with no answer of the type asked (the TS fakes answered `{}`): the call is recorded, the handler
    /// hands the error on.
    pub(crate) fn no_answer<T>() -> anyhow::Result<T> {
        Err(anyhow!("the fake has no answer"))
    }
}
