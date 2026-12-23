// What the handlers need of each service (the `AppServices` fields of handlers.ts), as traits.
//
// PORT-NOTE: TypeScript typed each field with the service's own interface (or a `Pick<>` of it) and its tests
// passed object literals holding only the methods a test called. Rust has no structural typing, so every field is
// one of the traits below: the real services implement them by forwarding (each `for <service>` clause, with the
// exceptions spelled out in a `= { .. }` body), a test implements the methods it fakes, and another platform's
// backend (Android) implements them over what it has.
//
// In a test build every method has a default body that panics with its name: what calling a method the TS test's
// object literal did not have did. Outside tests there is no default, so a service that lacks a method does not
// compile.

use std::path::PathBuf;

use indexmap::IndexMap;
use playout_shared::api::{
    AddManualGameInput, GetSteamFriendsOptions, LaunchGameOptions, MetadataSuggestionAction,
    RecompAnswerResult, RecompFolderKind, RecompImageOfferAnswer, RunningGame, SaveConflictKeep,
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
    OverlayState, PerformanceStatus, PowerChoice,
};
use playout_shared::overlay_extras::{
    IntelGraphicsStatus, LiveStats, OverlayExtrasStatus, PerfOverlayLevel,
};
use playout_shared::pc_saves::{PcSaveFolderCheck, PcSaveView};
use playout_shared::peerparty::{
    OfflineModeStatus, OfflinePlayOutcome, PeerPartyCompatible, PeerPartyInviteResult,
    PeerPartyOverlayStatus, PeerPartyPlayOptions, PeerPartySession, PeerPartyStatus,
};
use playout_shared::recomp::{
    GameFileState, GameRecomps, RecompAddInput, RecompBrowseView, RecompCatalogStatus,
    RecompCloudState, RecompExecutables, RecompHeldAnswer, RecompHeldImage, RecompImageOffer,
    RecompImportRequest, RecompImportResult, RecompImportScan, RecompLaunchResult, RecompRelease,
    RecompRepoCheck, RecompSaves, RecompSettingsView,
};
use playout_shared::types::{
    AccountStatus, AchievementsInfo, DiscoveredHost, EmulatorSetupStatus, EmulatorStatus, Game,
    GameUserPatch, ImportOwnedResult, InstallProgress, InstallQueueEntry, InstallResult,
    LaunchOption, LaunchResult, LibrarySnapshot, LocalDeleteOptions, LocalDeletePlan,
    LocalDeleteResult, MediaKind, MetadataCandidate, PairedHost, PerfSample, Platform, PlaySession,
    PowerAction, PowerMode, Ps3UpdateResult, RemoteLibrary, RetroAchievementsStatus, ScanResult,
    ScannedGame, Settings, SettingsPatch, SourceId, SourceStatus, SteamDlcInfo, SteamDlcResult,
    SteamScreenshot, StoreSourceId, StreamingStatus, SystemDefinition, SystemInfo, SystemStatus,
    UpdateStatus, WindowsSettingsPage,
};
use playout_shared::upgrades::{UpgradeAction, UpgradeStatus};
use playout_shared::vr_mods::{VrModRelease, VrModsView};
use playout_shared::web_viewer::{SteamLinkKind, WebViewerAction, WebViewerBounds, WebViewerState};

use crate::achievements::achievements_service::RemoteRomRead;
use crate::emulation::types::ImportEsdeResult;
use crate::host::BrowserWindow;

use super::adapters;

type R<T> = anyhow::Result<T>;

/// What a real service's method answered, as the seam's method answers it: itself, or `Ok(..)` of it where the
/// seam's method can fail and the service's cannot. It lets one forwarding line serve both.
pub trait IntoSeam<T> {
    fn into_seam(self) -> T;
}

impl<T> IntoSeam<T> for T {
    fn into_seam(self) -> T {
        self
    }
}

impl<T> IntoSeam<anyhow::Result<T>> for T {
    fn into_seam(self) -> anyhow::Result<T> {
        Ok(self)
    }
}

/// The value a forwarded call gives: awaited when the method is `[async]`.
macro_rules! seam_call {
    ([] $call:expr) => {
        $call
    };
    ([async] $call:expr) => {
        $call.await
    };
}

/// A forwarding method's body: the one written after `=`, else the plain forward.
macro_rules! seam_body {
    ([] $default:expr) => {
        $default
    };
    ([$body:block] $default:expr) => {
        $body
    };
}

/// One seam: the trait, and (with `for <service>`) the real service's implementation of it. A method forwards to the
/// service's method of the same name with the same arguments unless a `= { .. }` body says otherwise; `[async]` marks
/// an async method (`async` itself cannot be matched and passed on by `macro_rules`).
macro_rules! seam {
    (
        $(#[$meta:meta])*
        pub trait $name:ident {
            $(
                $(#[$mmeta:meta])*
                $([$asy:ident])? fn $method:ident(& $slf:ident $(, $arg:ident : $ty:ty)* $(,)?) $(-> $ret:ty)? $(= $body:block)? ;
            )*
        }
    ) => {
        $(#[$meta])*
        #[async_trait::async_trait]
        pub trait $name: Send + Sync {
            $(
                $(#[$mmeta])*
                #[cfg(not(test))]
                $($asy)? fn $method(& $slf $(, $arg: $ty)*) $(-> $ret)?;

                $(#[$mmeta])*
                #[cfg(test)]
                $($asy)? fn $method(& $slf $(, $arg: $ty)*) $(-> $ret)? {
                    $(let _ = &$arg;)*
                    panic!(concat!(
                        stringify!($name),
                        "::",
                        stringify!($method),
                        " is not faked in this test"
                    ))
                }
            )*
        }

        #[cfg(test)]
        impl $name for crate::ipc::handlers::testing::Unfaked {}
    };
    (
        $(#[$meta:meta])*
        pub trait $name:ident for $conc:ty {
            $(
                $(#[$mmeta:meta])*
                $([$asy:ident])? fn $method:ident(& $slf:ident $(, $arg:ident : $ty:ty)* $(,)?) $(-> $ret:ty)? $(= $body:block)? ;
            )*
        }
    ) => {
        seam! {
            $(#[$meta])*
            pub trait $name {
                $(
                    $(#[$mmeta])*
                    $([$asy])? fn $method(& $slf $(, $arg: $ty)*) $(-> $ret)?;
                )*
            }
        }

        #[async_trait::async_trait]
        impl $name for $conc {
            $(
                $($asy)? fn $method(& $slf $(, $arg: $ty)*) $(-> $ret)? {
                    seam_body!(
                        [$($body)?]
                        IntoSeam::into_seam(seam_call!([$($asy)?] <$conc>::$method($slf $(, $arg)*)))
                    )
                }
            )*
        }
    };
}

// --- settings, library, providers, scanning ----------------------------------------------------------------------

seam! {
    /// `settings: SettingsStore`.
    pub trait SettingsApi for crate::store::settings_store::SettingsStore {
        fn get(&self) -> Settings;
        /// Deep-merge a validated patch.
        fn update(&self, patch: SettingsPatch) -> Settings;
        /// Direct mutation for replace semantics (deleting keys from records).
        fn mutate(&self, mutator: Box<dyn FnOnce(&mut Settings) + Send>) -> Settings;
    }
}

seam! {
    /// `library: LibraryService`. It keeps giving main the full games; what goes to the screens passes through
    /// shared/library_game.
    pub trait LibraryApi for crate::services::library_service::LibraryService {
        fn snapshot(&self) -> LibrarySnapshot;
        /// The game as shown (the cloud's and the user's own metadata edit laid over).
        fn get_game_view(&self, id: &str) -> Option<Game>;
        /// A paired host's game with this PC's cloud and the user's own edit laid over.
        fn view_remote(&self, game: &Game) -> Game;
        fn view(&self, game: &Game) -> Game;
        /// `by_user`: the renderer's own patch (a favourite turned on or off is stamped for the favourites sync).
        fn update_game(&self, id: &str, patch: GameUserPatch, by_user: bool) -> R<Game> = {
            IntoSeam::into_seam(adapters::library_update_game(self, id, patch, by_user))
        };
        fn metadata_layers(&self, id: &str) -> R<MetadataLayers>;
        fn remote_metadata_layers(&self, game: &Game) -> R<MetadataLayers>;
        fn set_metadata_edit(
            &self,
            id: &str,
            edit: MetadataEdit,
            clear: Option<&[MetadataEditField]>
        ) -> R<Game>;
        fn clear_metadata_edit(&self, id: &str, fields: Option<&[MetadataEditField]>) -> R<Game>;
        fn set_remote_metadata_edit(
            &self,
            game: &Game,
            edit: MetadataEdit,
            clear: Option<&[MetadataEditField]>
        ) -> R<Game>;
        fn clear_remote_metadata_edit(
            &self,
            game: &Game,
            fields: Option<&[MetadataEditField]>
        ) -> R<Game>;
        fn remove_game(&self, id: &str) = {
            let _ = crate::services::library_service::LibraryService::remove_game(self, id);
        };
        fn get_sessions(&self, game_id: &str) -> Vec<PlaySession>;
        fn games(&self) -> Vec<Game>;
        /// The game, or the "unknown game" error.
        fn require_game(&self, id: &str) -> R<Game>;
        fn game_counts_by_platform(&self) -> IndexMap<String, i64>;
        fn register_platforms(&self, platforms: Vec<Platform>) = {
            let _ = crate::services::library_service::LibraryService::register_platforms(
                self, platforms,
            );
        };
        /// `mergeScan('manual', scanned, { markMissing: false })`: what the handlers read of its result.
        fn merge_manual_scan(&self, scanned: Vec<ScannedGame>) -> MergedScan = {
            adapters::library_merge_manual_scan(self, scanned)
        };
        fn set_media(&self, id: &str, kind: MediaKind, url: Option<&str>) = {
            let _ = crate::services::library_service::LibraryService::set_media(
                self, id, kind, url,
            );
        };
        /// `applyMetadata(id, { title, metadata, status }, { reason: 'import' })` of the ES-DE import; an error for a
        /// game that is not in the library (any more).
        fn apply_imported_metadata(
            &self,
            update: &crate::emulation::types::EsdeImportUpdate
        ) -> R<()> = {
            adapters::library_apply_imported_metadata(self, update)
        };
        /// `applyImportedState(id, { favorite, hidden, playCount, playtimeMinutes, lastPlayed, emulatorId })`.
        fn apply_imported_state(&self, update: &crate::emulation::types::EsdeImportUpdate) = {
            adapters::library_apply_imported_state(self, update)
        };
        fn clear_custom_media(&self, id: &str, kind: MediaKind) -> R<Game>;
        fn set_launch_options(&self, id: &str, scan_options: Vec<LaunchOption>) -> R<Game>;
    }
}

/// What the handlers read of `LibraryService.mergeScan`'s result.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MergedScan {
    pub new_game_ids: Vec<String>,
    /// Local art reported by the provider.
    pub local_media: Vec<MergedLocalMedia>,
}

/// One `LocalMediaImport` of a merge.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedLocalMedia {
    pub game_id: String,
    pub kind: MediaKind,
    pub path: String,
}

seam! {
    /// `providers: ProviderRegistry`: the handlers only use its manual provider.
    pub trait ProvidersApi for crate::providers::ProviderRegistry {
        [async] fn manual_add_game(&self, input: AddManualGameInput) -> R<ScannedGame> = {
            IntoSeam::into_seam(adapters::manual_add_game(self, input).await)
        };
        fn manual_platforms(&self) -> Vec<Platform> = {
            adapters::manual_platforms(self)
        };
        [async] fn manual_scan_folder(&self, folder: &str) -> R<Vec<ScannedGame>> = {
            IntoSeam::into_seam(adapters::manual_scan_folder(self, folder).await)
        };
        /// A PC game's other programs in its install folder.
        [async] fn manual_find_programs(&self, game: &Game) -> R<Vec<LaunchOption>> = {
            IntoSeam::into_seam(adapters::manual_find_programs(self, game).await)
        };
    }
}

seam! {
    /// `scan: ScanService`.
    pub trait ScanApi for crate::services::scan_service::ScanService {
        [async] fn source_statuses(&self) -> R<Vec<SourceStatus>>;
        /// Scan the given sources (all enabled ones when omitted).
        [async] fn run(&self, ids: Option<&[SourceId]>) -> R<ScanResult> = {
            IntoSeam::into_seam(adapters::scan_run(self, ids).await)
        };
    }
}

// --- emulation -----------------------------------------------------------------------------------------------------

seam! {
    /// `emulationMove?: EmulationMoveService`: moving the Emulation folder (Settings › Library), and where it may be.
    pub trait EmulationMoveApi for crate::emulation::emulation_move_service::EmulationMoveService {
        fn moving(&self) -> bool;
        /// Never inside PlayOut's install or data folder (a translated error).
        fn validate(&self, dir: Option<&str>) -> R<()>;
        [async] fn plan(&self, request: EmulationMoveRequest) -> R<EmulationMovePlan>;
        [async] fn start(&self, to: &str, mode: EmulationMoveMode) -> R<EmulationMoveResult>;
        fn cancel(&self);
        [async] fn offer(&self) -> Option<EmulationFolderOffer>;
        [async] fn answer_offer(&self) -> R<()>;
    }
}

seam! {
    /// `emulation: EmulationService`.
    pub trait EmulationApi for crate::emulation::EmulationServiceWithCache {
        fn systems(&self) -> Vec<SystemDefinition>;
        [async] fn system_infos(&self, game_counts: &IndexMap<String, i64>) -> R<Vec<SystemInfo>>;
        [async] fn emulators(&self) -> R<Vec<EmulatorStatus>>;
        [async] fn import_esde(&self, games: &[Game]) -> R<ImportEsdeResult>;
    }
}

seam! {
    /// `emulatorSetup: EmulatorSetupService`.
    pub trait EmulatorSetupApi for crate::emulator_setup::service::EmulatorSetupService {
        [async] fn status(&self) -> R<EmulatorSetupStatus>;
        /// Download and set up these emulators (all missing ones when omitted).
        [async] fn setup(&self, ids: Option<Vec<String>>) -> R<EmulatorSetupStatus> = {
            IntoSeam::into_seam(adapters::emulator_setup_setup(self, ids).await)
        };
        /// Resolves when the run ends, with its report; never rejects.
        [async] fn update(&self) -> R<EmulatorSetupStatus>;
    }
}

seam! {
    /// `ps3Updates: Pick<Ps3UpdateService, 'updatePs3Game'>`.
    pub trait Ps3UpdatesApi for crate::emulation::ps3_update_service::Ps3UpdateService {
        [async] fn update_ps3_game(&self, game_id: &str) -> R<Ps3UpdateResult>;
    }
}

seam! {
    /// `convert: ConvertService`.
    pub trait ConvertApi for crate::convert::convert_service::ConvertService {
        [async] fn status(&self) -> R<ConvertStatus>;
        [async] fn check(&self, request: &ConvertDirectionRequest) -> R<Vec<ConvertMissing>>;
        [async] fn start(&self, request: ConvertRequest) -> R<ConvertStatus>;
        /// Stop the run (not waited for by the handler).
        [async] fn stop(&self) = {
            crate::convert::convert_service::ConvertService::stop(self).await;
        };
        /// The folder a missing key goes in (made when it is not there yet).
        [async] fn place_folder(&self, need: ConvertNeed) -> R<PathBuf>;
    }
}

// --- launching -----------------------------------------------------------------------------------------------------

seam! {
    /// `launcher: LauncherService`.
    pub trait LauncherApi for crate::launcher::Launcher {
        [async] fn launch(&self, game: &Game, options: Option<LaunchGameOptions>) -> R<LaunchResult> = {
            IntoSeam::into_seam(adapters::launcher_launch(self, game, options).await)
        };
        /// The game currently tracked as running, if any.
        fn running(&self) -> Option<RunningGame> = {
            adapters::launcher_running(self)
        };
    }
}

seam! {
    /// `peerParty: PeerPartyService`: LAN play for eligible installed games, and Offline Mode's start.
    pub trait PeerPartyApi for crate::peerparty::service::PeerPartyService {
        [async] fn status(&self, game_id: &str) -> R<PeerPartyStatus> = {
            IntoSeam::into_seam(adapters::peer_party_status(self, game_id).await)
        };
        [async] fn play(&self, game_id: &str, options: PeerPartyPlayOptions) -> R<LaunchResult> = {
            IntoSeam::into_seam(
                crate::peerparty::service::PeerPartyService::play(self, game_id, Some(options)).await,
            )
        };
        [async] fn compatible(&self) -> R<PeerPartyCompatible>;
        fn session(&self) -> Option<PeerPartySession>;
        /// Play with Offline Mode on: started through PeerParty, refused, or to be started normally (with a notice).
        [async] fn play_offline(
            &self,
            game_id: &str,
            launch_option_id: Option<&str>
        ) -> R<OfflinePlayOutcome> = {
            IntoSeam::into_seam(adapters::peer_party_play_offline(self, game_id, launch_option_id).await)
        };
        [async] fn offline_status(&self) -> R<OfflineModeStatus>;
        /// `refreshOffline({ force: true })`.
        [async] fn refresh_offline_forced(&self) -> R<OfflineModeStatus> = {
            IntoSeam::into_seam(adapters::peer_party_refresh_offline_forced(self).await)
        };
    }
}

seam! {
    /// `peerPartyOverlay: PeerPartyOverlay`: the overlay's PeerParty tab.
    pub trait PeerPartyOverlayApi for crate::peerparty::overlay::PeerPartyOverlay {
        [async] fn status(&self) -> R<PeerPartyOverlayStatus>;
        [async] fn invite(&self) -> R<PeerPartyInviteResult>;
    }
}

// --- metadata ------------------------------------------------------------------------------------------------------

seam! {
    /// `metadata: MetadataService`.
    pub trait MetadataApi for crate::scrapers::types::MetadataService {
        /// Queue games for scraping; how many were accepted now.
        fn enqueue(&self, game_ids: &[String], options: EnqueueRequest) -> u32 = {
            adapters::metadata_enqueue(self, game_ids, options)
        };
        [async] fn search(&self, game_id: &str, query: &str) -> R<Vec<MetadataCandidate>>;
        [async] fn apply(&self, game_id: &str, candidate: MetadataCandidate) -> R<Game>;
        [async] fn refresh_live(&self, game_id: &str) -> R<()>;
        [async] fn refresh_active_players(&self) -> R<()>;
        [async] fn refresh_hltb_times(&self) -> R<()>;
        fn stop_hltb_times(&self);
    }
}

/// The `EnqueueOptions` the handlers set (scrapers/types.ts): the rest stay unset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EnqueueRequest {
    /// Re-run both lanes for games already 'done'. `None`: not given (`metadata.enqueue(ids)`).
    pub force: Option<bool>,
    /// Run a game whose last run found nothing even if that was a moment ago: a request by the user.
    pub retry_failed: Option<bool>,
    /// "Refresh missing": a 'done' game lacking some art runs the art fill for the missing kinds only.
    pub missing_art: Option<bool>,
}

seam! {
    /// `imageCache: ImageCache`.
    pub trait ImageCacheApi for crate::scrapers::ImageCache {
        /// Copy a file of this PC into the cache; its media:// URL, or None when it cannot be read.
        [async] fn import_local(&self, game_id: &str, kind: MediaKind, file_path: &str) -> Option<String> = {
            adapters::image_cache_import_local(self, game_id, kind, file_path).await
        };
        /// The user's own image, kept as `custom-<kind>.<ext>`.
        [async] fn import_custom(&self, game_id: &str, kind: MediaKind, file_path: &str) -> Option<String> = {
            adapters::image_cache_import_custom(self, game_id, kind, file_path).await
        };
        /// Delete the scraped files of one kind (or the game's whole folder); custom copies only go with `custom`.
        [async] fn remove(&self, game_id: &str, kind: Option<MediaKind>, custom: bool) -> R<()> = {
            IntoSeam::into_seam(adapters::image_cache_remove(self, game_id, kind, custom).await)
        };
    }
}

seam! {
    /// `steamScreenshots: SteamScreenshotsService`.
    pub trait SteamScreenshotsApi for crate::scrapers::steam_screenshots::SteamScreenshotsService {
        [async] fn for_game(&self, game_id: &str) -> R<Option<Vec<SteamScreenshot>>>;
    }
}

seam! {
    /// `steamTags?: Pick<SteamTagsService, 'refreshed' | 'checkWorkshop'>`.
    pub trait SteamTagsApi for crate::scrapers::steam_tags::SteamTagsService {
        /// The Workshop link's answer for games read before it was.
        fn refreshed(&self, game_ids: &[String]);
        [async] fn check_workshop(&self, game_id: &str) -> R<Option<bool>>;
    }
}

seam! {
    /// `ratings?: Pick<ReviewScoresService, 'refreshIgdb' | 'refreshMissing'>`.
    pub trait RatingsApi for crate::scrapers::review_scores::ReviewScoresService {
        /// Read the IGDB review scores again: of these games, or of every game (`None`).
        fn refresh_igdb(&self, game_ids: Option<&[String]>);
        fn refresh_missing(&self);
    }
}

seam! {
    /// `metadataCloud: Pick<MetadataCloudService, ..>`: sync, owner token, publish / suggest, suggestions.
    pub trait MetadataCloudApi for crate::metadata_cloud::service::MetadataCloudService {
        fn status(&self) -> MetadataCloudStatus;
        [async] fn set_config(&self, patch: MetadataCloudConfigPatch) -> R<MetadataCloudStatus>;
        [async] fn check_token(&self) -> R<MetadataCloudStatus>;
        [async] fn sync(&self) -> R<MetadataCloudStatus>;
        [async] fn suggestions(&self) -> R<Vec<MetadataSuggestion>>;
        [async] fn resolve_suggestion(
            &self,
            number: i64,
            action: MetadataSuggestionAction,
            head_sha: &str
        ) -> R<()> = {
            // The service takes the reviewed commit as optional (its own callers may have none); a screen always
            // names the one it showed.
            IntoSeam::into_seam(
                crate::metadata_cloud::service::MetadataCloudService::resolve_suggestion(
                    self,
                    number,
                    action,
                    Some(head_sha),
                )
                .await,
            )
        };
        [async] fn share_relay_url(&self) -> R<()>;
    }
}

// --- accounts, installs, sizes --------------------------------------------------------------------------------------

seam! {
    /// `accounts: AccountsService`.
    pub trait AccountsApi for crate::accounts::AccountsService {
        [async] fn get_accounts(&self) -> R<Vec<AccountStatus>>;
        [async] fn sign_in(&self, source: StoreSourceId) -> R<AccountStatus>;
        [async] fn sign_out(&self, source: StoreSourceId) -> R<AccountStatus>;
        [async] fn import_owned(&self, sources: Option<Vec<StoreSourceId>>) -> R<ImportOwnedResult>;
    }
}

seam! {
    /// `achievements: AchievementsService`.
    pub trait AchievementsApi for crate::achievements::achievements_service::AchievementsService {
        [async] fn get(&self, game_id: &str) -> R<Option<AchievementsInfo>>;
        /// A paired host's ROM with this PC's own RetroAchievements account.
        [async] fn get_remote(&self, game_id: &str) -> R<RemoteRomRead>;
        fn retro_status(&self) -> RetroAchievementsStatus;
        [async] fn sync_retro(&self) -> R<RetroAchievementsStatus>;
    }
}

seam! {
    /// `installSizes: InstallSizeService`.
    pub trait InstallSizesApi for crate::services::install_size::InstallSizeService {
        [async] fn refresh(&self, game_id: &str) -> R<Option<Game>>;
    }
}

seam! {
    /// `installs: InstallService`.
    pub trait InstallsApi for crate::installs::InstallService {
        [async] fn install_game(&self, id: &str) -> R<InstallResult>;
        fn cancel_install_tracking(&self, id: &str);
        fn get_installs(&self) -> Vec<InstallProgress>;
        fn get_install_queue(&self) -> Vec<InstallQueueEntry>;
        fn remove_from_install_queue(&self, id: &str);
        /// One place earlier (-1) or later (1).
        fn move_in_install_queue(&self, id: &str, delta: i32);
        /// `None`: every game of the queue.
        fn pause_install(&self, id: Option<&str>);
        fn resume_install(&self, id: Option<&str>);
    }
}

seam! {
    /// `localDelete: LocalDeleteService`: "Delete from this PC".
    pub trait LocalDeleteApi for crate::services::local_delete::LocalDeleteService {
        [async] fn plan(&self, id: &str) -> R<LocalDeletePlan>;
        [async] fn run(&self, id: &str, options: Option<LocalDeleteOptions>) -> R<LocalDeleteResult>;
    }
}

seam! {
    /// `steamDlc: Pick<SteamDlcService, 'steamDlc' | 'setSteamDlc' | 'openSteamDlcPage'>`.
    pub trait SteamDlcApi for crate::steam_dlc::service::SteamDlcService {
        [async] fn steam_dlc(&self, game_id: &str) -> R<SteamDlcInfo>;
        [async] fn set_steam_dlc(&self, game_id: &str, disabled: &[i64]) -> R<SteamDlcResult>;
        [async] fn open_steam_dlc_page(&self, game_id: &str) -> R<()>;
    }
}

seam! {
    /// `upgrades: Pick<UpgradesService, 'upgradeStatus' | 'runUpgrade' | 'cancelUpgrade' | 'busyFor'>`.
    pub trait UpgradesApi for crate::upgrades::service::UpgradesService {
        [async] fn upgrade_status(&self, game_id: &str) -> R<UpgradeStatus> = {
            IntoSeam::into_seam(adapters::upgrades_status(self, game_id).await)
        };
        [async] fn run_upgrade(&self, game_id: &str, action: UpgradeAction) -> R<UpgradeStatus>;
        [async] fn cancel_upgrade(&self, game_id: &str) -> R<()>;
        /// Whether an upgrade is changing the game's files now (`busyFor(id)` is not null).
        fn is_busy_for(&self, game_id: &str) -> bool = {
            crate::upgrades::service::UpgradesService::busy_for(self, game_id).is_some()
        };
    }
}

seam! {
    /// `updates: UpdateService`.
    pub trait UpdatesApi for crate::updates::UpdateService {
        fn status(&self) -> UpdateStatus;
        [async] fn check(&self) -> R<UpdateStatus>;
        [async] fn download(&self) -> R<UpdateStatus>;
        fn install(&self) -> R<UpdateStatus>;
    }
}

// --- system --------------------------------------------------------------------------------------------------------

seam! {
    /// `system: SystemService`.
    pub trait SystemApi for crate::system::SystemService {
        [async] fn status(&self) -> R<SystemStatus>;
        [async] fn set_volume(&self, level: f64) -> R<()>;
        [async] fn set_muted(&self, muted: bool) -> R<()>;
        [async] fn set_brightness(&self, percent: f64) -> R<()>;
        [async] fn set_power_mode(&self, mode: PowerMode) -> R<()>;
        /// Never 'exit' or 'minimize': the handler does those itself.
        [async] fn power_action(&self, action: PowerAction) -> R<()>;
        [async] fn open_windows_settings(&self, page: WindowsSettingsPage) -> R<()>;
        [async] fn perf(&self) -> R<PerfSample>;
    }
}

seam! {
    /// `controllerWake: Pick<ControllerWakeService, 'status'>`: wake with the Xbox button.
    pub trait ControllerWakeApi for crate::controller_wake::service::ControllerWakeService {
        [async] fn status(&self) -> R<ControllerWakeStatus>;
    }
}

seam! {
    /// `window`: the main window.
    pub trait WindowApi for crate::window::MainWindowHandle {
        fn get(&self) -> Option<BrowserWindow>;
        fn set_fullscreen(&self, fullscreen: bool);
        fn is_fullscreen(&self) -> bool;
        fn minimize(&self);
        fn restore(&self);
        fn focus(&self);
    }
}

// --- recompilations, PC saves, VR mods -------------------------------------------------------------------------------

seam! {
    /// `recomp: RecompService`: the UP button, the Recompilation page, Settings › Recompilations.
    pub trait RecompApi for crate::recomp::service::RecompService {
        [async] fn get_game_recomps(&self, game_id: &str) -> R<Option<GameRecomps>>;
        [async] fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> R<()>;
        [async] fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> R<()>;
        [async] fn update_recomp(&self, recomp_id: &str) -> R<()>;
        [async] fn set_recomp_version(&self, recomp_id: &str, tag: Option<&str>) -> R<()>;
        [async] fn update_all_recomps(&self) -> R<()>;
        [async] fn check_recomp_updates(&self) -> R<IndexMap<String, String>>;
        [async] fn uninstall_recomp(&self, recomp_id: &str) -> R<()>;
        [async] fn launch_recomp(&self, game_id: &str, recomp_id: Option<&str>) -> R<RecompLaunchResult>;
        [async] fn get_recomp_releases(&self, recomp_id: &str) -> R<Vec<RecompRelease>>;
        [async] fn get_recomp_readme(&self, recomp_id: &str) -> R<String>;
        [async] fn pick_recomp_game_file(
            &self,
            game_id: &str,
            recomp_id: &str,
            need_id: &str
        ) -> R<Vec<GameFileState>>;
        [async] fn set_recomp_game_file(
            &self,
            game_id: &str,
            recomp_id: &str,
            need_id: &str,
            path: Option<&str>
        ) -> R<Vec<GameFileState>>;
        [async] fn list_recomp_executables(&self, recomp_id: &str) -> R<RecompExecutables>;
        [async] fn set_recomp_executable(&self, recomp_id: &str, path: Option<&str>) -> R<RecompExecutables>;
        [async] fn pick_recomp_executable(&self, recomp_id: &str) -> R<RecompExecutables>;
        [async] fn get_recomp_image_offers(&self) -> R<Vec<RecompImageOffer>>;
        [async] fn answer_recomp_image_offer(
            &self,
            key: &str,
            answer: RecompImageOfferAnswer
        ) -> R<RecompAnswerResult>;
        [async] fn ask_recomp_image_delete(&self, game_id: &str, recomp_id: &str) -> R<RecompImageOffer>;
        [async] fn get_recomp_held_images(&self) -> R<Vec<RecompHeldImage>>;
        [async] fn answer_recomp_held_image(
            &self,
            hold_id: &str,
            answer: RecompHeldAnswer
        ) -> R<RecompAnswerResult>;
        [async] fn get_recomp_settings(&self) -> R<RecompSettingsView>;
        [async] fn browse_recomps(&self) -> R<RecompBrowseView>;
        [async] fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> R<()>;
        [async] fn add_recomp_to_library(&self, recomp_id: &str) -> R<String>;
        [async] fn check_recomp_repo(&self, url: &str) -> R<RecompRepoCheck>;
        [async] fn add_recomp(&self, input: RecompAddInput) -> R<playout_shared::api::AddRecompResult>;
        [async] fn remove_added_recomp(&self, recomp_id: &str, uninstall: bool) -> R<()>;
        [async] fn read_recomp_clipboard(&self) -> R<String>;
        [async] fn scan_recomp_import(&self, paths: Option<&[String]>) -> R<Option<RecompImportScan>>;
        [async] fn import_recomps(&self, items: &[RecompImportRequest]) -> R<RecompImportResult>;
        [async] fn cancel_recomp_import(&self) -> R<()>;
        [async] fn refresh_recomp_catalog(&self) -> R<RecompCatalogStatus>;
        [async] fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> R<()>;
        [async] fn set_recomp_save_paths(&self, recomp_id: &str, paths: Option<&[String]>) -> R<Vec<String>>;
        [async] fn add_recomp_save_folder(&self, recomp_id: &str, path: Option<&str>) -> R<Vec<String>>;
        [async] fn get_recomp_saves(&self, recomp_id: &str) -> R<RecompSaves>;
        [async] fn find_recomp_save_folders(&self, recomp_id: &str) -> R<RecompSaves>;
        [async] fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> R<()>;
        [async] fn sync_recomp_saves(&self, recomp_id: &str) -> R<RecompCloudState>;
        [async] fn resolve_recomp_conflict(&self, recomp_id: &str, keep: SaveConflictKeep) -> R<RecompCloudState>;
        [async] fn open_recomp_folder(&self, recomp_id: &str, which: RecompFolderKind) -> R<()>;
        /// The Recompilations folder (where every recompilation is installed).
        [async] fn install_root(&self) -> R<PathBuf>;
    }
}

seam! {
    /// `pcSaves: PcSavesService`: the save folders of games the user added, copied to the Emulation folder.
    pub trait PcSavesApi for crate::pc_saves::service::PcSavesService {
        [async] fn view(&self, game_id: &str) -> R<Option<PcSaveView>>;
        [async] fn inspect(&self, game_id: &str, path: &str) -> R<PcSaveFolderCheck>;
        [async] fn set_folder(&self, game_id: &str, path: Option<&str>) -> R<PcSaveView>;
        [async] fn sync_now(&self, game_id: &str) -> R<PcSaveView>;
        [async] fn resolve(&self, game_id: &str, keep: SaveConflictKeep) -> R<PcSaveView>;
        [async] fn answer_copy(&self, game_id: &str, use_: bool) -> R<PcSaveView>;
    }
}

seam! {
    /// `vrMods: VrModsService`: Settings › VR and its browser.
    pub trait VrModsApi for crate::vr_mods::service::VrModsService {
        [async] fn get_vr_mods(&self) -> R<VrModsView>;
        [async] fn get_vr_mod_releases(&self, mod_id: &str) -> R<Vec<VrModRelease>>;
        [async] fn get_vr_mod_readme(&self, mod_id: &str) -> R<String>;
        [async] fn download_vr_mod(&self, mod_id: &str, tag: Option<&str>) -> R<()>;
        [async] fn update_vr_mod(&self, mod_id: &str) -> R<()>;
        [async] fn check_vr_mod_updates(&self) -> R<IndexMap<String, String>>;
        [async] fn remove_vr_mod(&self, mod_id: &str) -> R<()>;
        [async] fn open_vr_mod_folder(&self, mod_id: Option<&str>) -> R<()>;
    }
}

// --- streaming -------------------------------------------------------------------------------------------------------

seam! {
    /// `streaming: StreamingService`.
    pub trait StreamingApi for crate::streaming::streaming_service::StreamingService {
        [async] fn status(&self) -> R<StreamingStatus>;
        [async] fn start_pairing(&self) -> R<StreamingStatus>;
        [async] fn cancel_pairing(&self) -> R<StreamingStatus>;
        [async] fn remove_client(&self, client_id: &str) -> R<StreamingStatus>;
        [async] fn find_hosts(&self) -> R<Vec<DiscoveredHost>>;
        [async] fn first_start_hosts(&self) -> R<Vec<DiscoveredHost>>;
        [async] fn pair_host(&self, address: &str, pin: &str) -> R<PairedHost>;
        [async] fn remove_host(&self, host_id: &str) -> R<StreamingStatus>;
        [async] fn set_host_address(&self, host_id: &str, address: Option<&str>) -> R<StreamingStatus>;
        [async] fn remote_library(&self) -> R<RemoteLibrary>;
        [async] fn refresh_remote_library(&self) -> R<RemoteLibrary>;
        [async] fn stream_game(&self, game_id: &str, host_id: Option<&str>) -> R<()>;
        [async] fn stop_stream(&self) -> R<()>;
        [async] fn set_remote_favorite(&self, game_id: &str, favorite: bool) -> R<()>;
        [async] fn download_remote_rom(&self, game_id: &str) -> R<()>;
        [async] fn cancel_remote_rom_download(&self, game_id: &str) -> R<()>;
        /// A host-only game (`remote:` id) as its host offers it; None for a game no paired host has.
        [async] fn remote_game_base(&self, game_id: &str) -> R<Option<Game>>;
        /// Have every paired host rescan its library.
        [async] fn scan_hosts(&self) -> R<()>;
        /// The host's achievement list of one of its games.
        [async] fn achievements_for(&self, game_id: &str) -> R<Option<AchievementsInfo>>;
    }
}

// --- the overlay and what it controls ----------------------------------------------------------------------------------

seam! {
    /// `overlay: OverlaySuite`: the home button, the overlay and what it controls. The suite's own services
    /// (`performance`, `memory`, `extras`, `intel`) are reached through it.
    pub trait OverlayApi for crate::overlay::suite::OverlaySuite {
        fn home_status(&self) -> HomeButtonStatus;
        fn start_capture(&self);
        fn stop_capture(&self);
        [async] fn open(&self) -> R<()>;
        [async] fn close(&self) -> R<()>;
        fn overlay_state(&self) -> OverlayState;
        /// The overlay's own window, when it has one.
        fn overlay_window(&self) -> Option<BrowserWindow>;
        [async] fn show_play_out(&self) -> R<()>;
        [async] fn quit_running_game(&self) -> R<bool>;
        /// `profile` None: 'none' (back to how Windows was). `for_game`: `None` not given, `Some(None)` clears the
        /// game's own profile.
        [async] fn apply_power_profile(
            &self,
            profile: Option<PowerChoice>,
            for_game: Option<Option<&str>>,
            target_fps: Option<u32>
        ) -> R<PerformanceStatus> = {
            IntoSeam::into_seam(adapters::overlay_apply_power_profile(self, profile, for_game, target_fps).await)
        };
        [async] fn remove_power_helper(&self) -> R<PerformanceStatus>;
        [async] fn display(&self) -> R<Option<DisplayStatus>>;
        [async] fn set_display_mode(&self, mode: DisplayMode) -> R<Option<DisplayStatus>>;
        [async] fn media_session(&self) -> R<Option<MediaSession>>;
        [async] fn media_control(&self, action: MediaAction) -> R<Option<MediaSession>>;
        [async] fn music_library(&self) -> R<MusicLibrary>;
        /// `performance.refresh()`.
        [async] fn performance_refresh(&self) -> R<PerformanceStatus> = {
            IntoSeam::into_seam(self.performance.refresh().await)
        };
        /// `performance.installHelper()`.
        [async] fn performance_install_helper(&self) -> R<PerformanceStatus> = {
            IntoSeam::into_seam(self.performance.install_helper().await)
        };
        /// `memory.status()`.
        fn memory_status(&self) -> MemoryStatus = {
            self.memory.status()
        };
        /// `memory.freeNow()`.
        [async] fn memory_free_now(&self) -> R<MemoryStatus> = {
            IntoSeam::into_seam(self.memory.free_now().await)
        };
        /// `extras.status()`.
        [async] fn extras_status(&self) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.status().await)
        };
        /// `extras.liveStats()`.
        [async] fn extras_live_stats(&self) -> R<LiveStats> = {
            IntoSeam::into_seam(self.extras.live_stats().await)
        };
        /// `extras.setFrameLimit(fps)`.
        [async] fn extras_set_frame_limit(&self, fps: u32) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.set_frame_limit(i64::from(fps)).await)
        };
        /// `extras.setSync(enabled)`.
        [async] fn extras_set_sync(&self, enabled: bool) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.set_sync(enabled).await)
        };
        /// `extras.setPerfOverlay(level)`.
        [async] fn extras_set_perf_overlay(&self, level: PerfOverlayLevel) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.set_perf_overlay(level).await)
        };
        /// `extras.setAutoHdr(enabled)`.
        [async] fn extras_set_auto_hdr(&self, enabled: bool) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.set_auto_hdr(enabled).await)
        };
        /// `extras.setCpuBoost(enabled)`.
        [async] fn extras_set_cpu_boost(&self, enabled: bool) -> R<OverlayExtrasStatus> = {
            IntoSeam::into_seam(self.extras.set_cpu_boost(enabled).await)
        };
        /// `intel.status()`.
        [async] fn intel_status(&self) -> R<IntelGraphicsStatus> = {
            IntoSeam::into_seam(self.intel.status().await)
        };
        /// `intel.set('enduranceGaming', value)`.
        [async] fn intel_set_endurance_gaming(&self, value: &str) -> R<IntelGraphicsStatus> = {
            IntoSeam::into_seam(adapters::intel_set_endurance_gaming(self, value).await)
        };
    }
}

seam! {
    /// `friends: FriendsService`: the overlay's Friends tab.
    pub trait FriendsApi for crate::friends::steam_friends::FriendsService {
        [async] fn list(&self, options: Option<GetSteamFriendsOptions>) -> R<SteamFriendsStatus> = {
            Ok(crate::friends::steam_friends::FriendsService::list(
                self,
                options.map(|o| crate::friends::steam_friends::ListOptions { refresh: o.refresh }),
            )
            .await)
        };
        /// Close the overlay and open Steam's chat with that friend.
        [async] fn message(&self, steam_id: &str) -> R<()>;
    }
}

seam! {
    /// `webViewer: WebViewer`: the in-app web viewer of the game page's Steam links.
    pub trait WebViewerApi for crate::web_viewer::viewer::WebViewer {
        [async] fn open(&self, kind: SteamLinkKind, app_id: i64) -> R<WebViewerState>;
        fn close(&self);
        [async] fn action(&self, action: WebViewerAction) -> R<()>;
        [async] fn scroll(&self, delta_y: f64) -> R<()>;
        fn set_bounds(&self, bounds: WebViewerBounds);
        fn set_visible(&self, visible: bool);
    }
}
