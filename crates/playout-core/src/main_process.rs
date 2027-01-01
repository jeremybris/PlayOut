//! The main process's entry (`src/main/index.ts`): the command line, the last-resort error handler, the start-up
//! sequence, every service's construction and the wiring between them, and the closing saves.
//!
//! The binary crate sets its [`Host`] (`crate::host::set_host`) and awaits [`run`]. `run` is the original's module
//! body: it registers the `media://` scheme, reads the command line, and either answers `--stream-launch` or takes the
//! single-instance lock and runs [`start`] (the original's `main`). [`start`] returns the [`App`]: the services
//! the original kept alive in `main`'s closures.
//!
//! # How the other modules are called
//!
//! This file was written while the modules it wires were being ported, so it calls them by the names PORTING.md
//! predicts. The conventions used throughout (one place to look when a name turns out different):
//!
//! * `createFoo(deps)` → `create_foo(FooDeps { .. }) -> Foo`, kept here as `Arc<Foo>`; a class → `Foo::new(..)`.
//! * A deps field that is a service (`LibraryService`, a `Pick<..>` of one, an inline `{ getGame(id) }`) takes the
//!   `Arc` of the service. A deps field that is a function takes `Arc<dyn Fn(..) + Send + Sync>`; one that returned a
//!   promise returns a `BoxFuture<'static, T>` (written here as `async move { .. }.boxed()`).
//! * An optional deps field (`x?: T`) is an `Option<T>`; the ones the original left out are written `None`.
//! * An inline object type of a deps field (`paths: { upgradesDir, .. }`) is a struct named `<Deps><Field>`
//!   (`UpgradesServiceDepsPaths`); a named interface of methods (`RecompDialogs`, `RecompGames`) is a trait, which
//!   a private struct of this file implements.
//! * `events.on('a:b', listener)` → `events.on(PlayOutEventName::AB, |event: &PlayOutEvent| ..)`;
//!   `events.emit('a:b', payload)` → `events.emit(PlayOutEvent::AB(payload))`.
//! * `settings.onChange(listener)` hands the listener the new `Settings` by reference.
//! * Paths are `PathBuf` / `&Path`; a path kept in settings or in a game record is a `String`.
//! * A late-bound `let x: T | null = null` that a closure reads is a [`Late<T>`].

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, Context as _};
use async_trait::async_trait;
use futures::future::{join_all, BoxFuture};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use playout_shared::api::Unsubscribe;
use playout_shared::convert::ConvertStatus;
use playout_shared::emulation_move::EmulationMoveProgress;
use playout_shared::host_platform::{host_caps, host_platform_of_node, HostCaps, HostPlatform};
use playout_shared::i18n::core::{Translate, TranslateVars};
use playout_shared::panics::panic_text;
use playout_shared::parked_notices::ParkedNoticeChannel;
use playout_shared::peerparty::{PeerPartyOverlayTarget, PEERPARTY_FOLDER};
use playout_shared::recomp::RecompLaunchResult;
use playout_shared::translate_vars;
use playout_shared::types::*;
use playout_shared::upgrades::{upgrade_running_message, UPGRADES_FOLDER};
use playout_shared::vr_mods::VR_MODS_FOLDER;
use playout_shared::web_viewer::WebViewerState;

use crate::accounts::{create_accounts_service, AccountsDeps, AccountsService, SteamTokens};
use crate::achievements::achievements_service::{
    create_achievements_service, AchievementsDeps, AchievementsOptions, AchievementsService,
    RemoteGamesSource, SteamRead,
};
use crate::achievements::epic::EpicAccountCredential;
use crate::achievements::gog::GogAccountCredential;
use crate::achievements::retroachievements::{
    configure_retro_achievements, ConfigureRetroAchievementsOptions,
};
use crate::achievements::steam::{SteamCredential, SteamKeyCredential, SteamTokenCredential};
use crate::controller_wake::scripts::read_wake_devices;
use crate::controller_wake::service::{
    create_controller_wake_service, ControllerWakeDeps, ControllerWakeService,
};
use crate::convert::auto_trim::{
    create_auto_trim_service, helper_xbox_info, AutoTrimDeps, AutoTrimService,
};
use crate::convert::convert_service::{create_convert_service, ConvertService, ConvertServiceDeps};
use crate::convert::xbox_helper::{chd_read, sweep_partials, HELPER_EXE};
use crate::diag_log::{create_diag_log, DiagLog};
use crate::emulation::disc_id::{ChdReader, ChdSlice};
use crate::emulation::emulation_dir::{
    emulation_dir_of, ensure_default_emulation_dir, keep_roms_root_in_sync,
    set_documents_on_first_start, EnsureEmulationDirDeps, RomsRootSyncDeps,
    SetDocumentsOnFirstStartOptions,
};
use crate::emulation::emulation_location::{
    documents_emulation_dir, forbidden_roots, is_same_or_inside, ForbiddenRoot, ForbiddenRootKind,
    ForbiddenRootsInput,
};
use crate::emulation::emulation_move_service::{
    create_emulation_move_service, EmulationMoveService, EmulationMoveServiceDeps,
};
use crate::emulation::generated_folders::{generate_folders_at, GeneratedFolderKind};
use crate::emulation::launch_command::launches_with;
use crate::emulation::ps3_hdd::set_ps3_chd_reader;
use crate::emulation::ps3_update_service::{
    create_ps3_update_service, Ps3UpdateService, Ps3UpdateServiceDeps,
};
use crate::emulation::{
    create_emulation_service, resolve_paths, EmulationServiceDeps, EmulationServiceWithCache,
};
use crate::emulator_setup::archive::{extract_archive, ExtractArchiveDeps, ExtractArchiveOptions};
use crate::emulator_setup::download::{download_file, fetch_json, fetch_text, HttpDeps};
use crate::emulator_setup::run::{
    compressed_power_shell_args, run_elevated, run_process, RunElevatedOptions, RunOptions,
};
use crate::emulator_setup::service::{
    create_emulator_setup_service, emulator_root_candidates, rebase_path, EmulatorSetupDeps,
    EmulatorSetupService,
};
use crate::emulator_setup::sevenzip::ensure_seven_zip;
use crate::emulator_setup::types::ResolvedDownload;
use crate::events::{create_renderer_broadcast, BroadcastTargets, EventBus};
use crate::favorites::custom_filters_follow::follow_custom_filters;
use crate::favorites::favorites_file::{
    create_favorites_backup, is_favorites_file_path, FavoritesBackup, FavoritesBackupDeps,
};
use crate::friends::steam_friends::{create_friends_service, FriendsService, FriendsServiceDeps};
use crate::full_gc::full_gc;
use crate::game_database::service::{GameDatabaseDeps, GameDatabaseService};
use crate::home_button::io::parse_tasklist;
use crate::host::updater::AppUpdater;
use crate::host::{
    Bitmap, Bounds, BrowserWindow, Host, HostEvent, LoginItemSettings, OpenDialogOptions,
    OpenDialogProperty, PathName, Size, TrayId, TrayMenuItem, TrayOptions, WindowContent,
    WindowEvent, APP_USER_MODEL_ID, USER_DATA_DIR_SWITCH,
};
use crate::i18n::{on_main_language_change, setup_language, t_main};
use crate::installs::queue::{create_install_queue, InstallQueue, InstallQueueDeps};
use crate::installs::{create_install_service, InstallDeps, InstallService};
use crate::ipc::handlers::{create_handlers, ApiHandlers, AppServices, AppServicesWindowPark};
use crate::ipc::register::{register_ipc, RegisterIpcOptions};
use crate::launcher::{create_launcher, Launcher, LauncherDeps, LauncherService, WindowController};
use crate::logger::{create_logger, init_logger, log_file_path, mirror_log_to, Logger};
use crate::media::music_protocol::{register_music_protocol, MusicProtocolDeps};
use crate::media_protocol::{install_media_protocol, register_media_scheme, RemoteMediaResolver};
use crate::memory_log::{
    renderer_labels, start_memory_log, MemoryLog, MemoryLogDeps, MemoryUsage, RendererInfo,
};
use crate::metadata_cloud::service::{MetadataCloudDeps, MetadataCloudService};
use crate::metadata_edits::cloud_overlay::MetadataCloudOverlay;
use crate::metadata_edits::remote_edits::{remote_edits_json_store, RemoteMetadataEdits};
use crate::open_dialogs::{open_dialog_count, show_open_dialog};
use crate::overlay::ingame::helper::{create_ingame_helper, IngameHelperDeps};
use crate::overlay::suite::{
    create_overlay_suite, OverlaySuite, OverlaySuiteDeps, OverlaySuiteDepsMainWindow,
};
use crate::pc_saves::service::{create_pc_saves_service, PcSavesDeps, PcSavesService};
use crate::peerparty::overlay::{
    create_peer_party_overlay, InviteWork, PeerPartyOverlay, PeerPartyOverlayDeps,
};
use crate::peerparty::prefs::DATA_DIR_NAME;
use crate::peerparty::service::{
    create_peer_party_service, PeerPartyService, PeerPartyServiceDeps, RefreshOfflineOptions,
};
use crate::providers::gog_galaxy_hidden::{
    gog_hidden_ids, read_galaxy_hidden_gog_ids, GalaxyHiddenOptions,
};
use crate::providers::steam::read_steam_hidden_apps;
use crate::providers::{create_providers, ProviderDeps, ProviderRegistry};
use crate::recomp::achievements::{create_recomp_achievements, RecompAchievementsDeps};
use crate::recomp::service::{
    create_recomp_service, ChooseFileOptions, HeldEntry, HeldOutcome, HoldFolderOptions,
    HoldImageOptions, HoldResult, ImageActionResult, ImagePlan, ImagePlanOptions,
    OriginalImageFiles, RecompDialogs, RecompGames, RecompGamesAddEntryInput, RecompGamesAddInput,
    RecompService, RecompServiceDeps, RestoreCard, UnpackedFolderPlan,
};
use crate::recomp::state::recomp_root_candidates;
use crate::scrapers::art_bench::{run_art_bench, ArtBenchDeps};
use crate::scrapers::gmr::{create_gmr_source, GmrSourceDeps};
use crate::scrapers::igdb::IGDB_SCRAPER;
use crate::scrapers::igdb_login::{when_credentials_settle, IGDB_LOGIN, IGDB_LOGIN_FILE};
use crate::scrapers::launchbox_players::{
    create_local_players, LocalPlayersDeps, LocalPlayersService,
};
use crate::scrapers::missing_art::{
    check_art_sources_since_last_run, queue_missing, save_art_sources, watch_art_keys,
    ArtKeyWatchDeps, ArtSourcesStartupDeps, QueueMissingOptions, ART_SOURCES_FILE,
    ART_STARTUP_CHECK_MS,
};
use crate::scrapers::review_scores::{
    create_review_scores, fill_synced_igdb_scores, igdb_credentials_key, ReviewScoresDeps,
    ReviewScoresService,
};
use crate::scrapers::screenscraper::SCREEN_SCRAPER_SCRAPER;
use crate::scrapers::screenshot_mirror::{create_screenshot_mirror, ScreenshotMirrorDeps};
use crate::scrapers::steam_screenshots::{
    create_steam_screenshots, SteamScreenshotsDeps, SteamScreenshotsService,
};
use crate::scrapers::steam_store::{clear_steam_caches, steam_app_id_of};
use crate::scrapers::steam_tags::{
    create_steam_tags, SteamTagsDeps, SteamTagsRemote, SteamTagsService,
};
use crate::scrapers::steamgriddb::STEAM_GRID_DB_SCRAPER;
use crate::scrapers::thegamesdb::THE_GAMES_DB_SCRAPER;
use crate::scrapers::types::{ArtSeed, EnqueueOptions, MetadataService, Scraper};
use crate::scrapers::{
    create_image_cache, create_metadata_service, CreateImageCacheDeps, ImageCache, MetadataDeps,
    MetadataServiceOptions,
};
use crate::services::install_size::{
    create_install_size_service, InstallSizeDeps, InstallSizeOptions, InstallSizeService,
};
use crate::services::library_service::{
    AddRecompEntryGameInput, AddRecompGameInput, ApplyMetadataOptions, LibraryService,
    MetadataUpdate, UpdateGameOptions,
};
use crate::services::local_delete::{
    create_local_delete_service, LocalDeleteDeps, LocalDeleteService,
};
use crate::services::scan_service::{
    create_scan_service, startup_scan_sources, ScanDeps, ScanService,
};
use crate::sleep::service::{create_sleep_wake_service, SleepWakeDeps, SleepWakeService};
use crate::steam_dlc::service::{create_steam_dlc_service, SteamDlcDeps, SteamDlcService};
use crate::store::bounded::{bounded, flush_stores, Bounded, FlushableStore};
use crate::store::coop_leftovers::{
    remove_coop_leftovers, windows_drive_roots, CoopLeftoversDeps, CoopLeftoversLog,
};
use crate::store::json_store::{on_store_write_error, on_store_write_trace};
use crate::store::library_store::LibraryStore;
use crate::store::sessions_store::SessionsStore;
use crate::store::settings_store::SettingsStore;
use crate::store::tmp_sweep::{sweep_orphan_tmp_files, TmpSweepOptions};
use crate::streaming::firewall::{create_host_firewall, HostFirewallDeps};
use crate::streaming::stream_launch::{
    has_stream_launch_flag, run_stream_launch_client, stream_launch_pipe_name,
    StreamLaunchClientOptions, STREAM_LAUNCH_FLAG,
};
use crate::streaming::streaming_service::{
    create_streaming_service, HostArtKind, ImportFromHostUpdate, LaunchKeptResult,
    PartialStreamingIo, ScreenSize, StreamingIo, StreamingService, StreamingServiceDeps,
    StreamingServiceDepsIgdbLogin, StreamingServiceDepsLibraryTabs, StreamingServiceDepsPlaytime,
    StreamingServiceDepsSteamAchievements,
};
use crate::streaming::upnp::{UpnpClient, UpnpGateway};
use crate::system::drives::list_fixed_drives;
use crate::system::ps_pool::{create_ps_pool, PsPool, PsPoolOptions};
use crate::system::ps_worker::{create_ps_worker, PsWorker, PsWorkerOptions};
use crate::system::{create_system_service, SystemService, SystemServiceOptions};
use crate::tray::{create_close_to_tray, CloseToTray, CloseToTrayOptions, TrayActions, TrayIcon};
use crate::updates::{create_update_service, UpdateService, UpdateServiceDeps};
use crate::upgrades::aio::spawn_detached;
use crate::upgrades::auto_compress::{
    create_auto_compress_service, AutoCompressDeps, AutoCompressService,
};
use crate::upgrades::auto_compress_checks::{
    create_auto_compress_checks, folder_activity, folder_created_at, AutoCompressCheckDeps,
};
use crate::upgrades::scskiller::spawn_tool;
use crate::upgrades::service::{
    create_upgrades_service, spawn_compact, upgrades_dir_beside, verify_signer, UpgradesService,
    UpgradesServiceDeps, UpgradesServiceDepsArchive, UpgradesServiceDepsHttp,
    UpgradesServiceDepsPaths,
};
use crate::util::app_origin::is_app_url;
use crate::util::fs::path_exists;
use crate::util::install_move::{
    read_install_move, record_install_move, remember_install_dir, InstallMove,
};
use crate::util::paths::login_item_path;
use crate::vr_mods::service::{create_vr_mods_service, VrModsService, VrModsServiceDeps};
use crate::web_viewer::viewer::{create_web_viewer, WebViewer, WebViewerDeps};
use crate::window::{create_main_window, MainWindowHandle, MainWindowOptions};
use crate::window_park::{
    create_window_park, follow_overlay_for_status_poll, prepare_main_page_unload,
    status_poll_after_wake, FollowOverlayForStatusPollOptions, ParkState, ParkedEventListener,
    PrepareMainPageUnloadOptions, StatusPollAfterWakeOptions, WindowPark, WindowParkDeps,
};

// ---------------------------------------------------------------------------------------------------------------
// Small helpers the wiring needs (what closures and timers were in the original)
// ---------------------------------------------------------------------------------------------------------------

/// Clone the named values, then evaluate the expression (a `move` closure that captures the clones).
macro_rules! cl {
    ($($name:ident),+ => $body:expr) => {{
        $(let $name = $name.clone();)+
        $body
    }};
}

/// A value set after the closures that read it were made (the original's `let x: T | null = null`, assigned
/// further down in `main`). Cloning gives another handle to the same slot.
pub struct Late<T>(Arc<RwLock<Option<T>>>);

impl<T> Clone for Late<T> {
    fn clone(&self) -> Self {
        Late(self.0.clone())
    }
}

impl<T> Default for Late<T> {
    fn default() -> Self {
        Late(Arc::new(RwLock::new(None)))
    }
}

impl<T: Clone> Late<T> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, value: T) {
        *self.0.write() = Some(value);
    }

    /// The value, once set.
    pub fn get(&self) -> Option<T> {
        self.0.read().clone()
    }
}

/// `setTimeout(fn, ms).unref()`: runs once unless aborted first. Never keeps PlayOut from closing.
fn set_timeout(ms: u64, run: impl FnOnce() + Send + 'static) -> AbortHandle {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        run();
    })
    .abort_handle()
}

/// `setInterval(fn, ms).unref()`.
fn set_interval(ms: u64, mut run: impl FnMut() + Send + 'static) -> AbortHandle {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(Duration::from_millis(ms));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick of a tokio interval is immediate; setInterval's first call is one period later.
        ticks.tick().await;
        loop {
            ticks.tick().await;
            run();
        }
    })
    .abort_handle()
}

/// `void promise.catch(log)`: a task nobody waits for, which tells its own errors.
fn detach(task: impl std::future::Future<Output = ()> + Send + 'static) {
    tokio::spawn(log_panic(create_logger("main"), task));
}

/// `Date.now()`.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `path` as the text the original kept (settings, messages, command lines).
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `tMain` as the [`Translate`] the shared helpers take.
fn main_translate() -> Translate {
    Arc::new(|key: &str, vars: Option<&TranslateVars>| t_main(key, vars))
}

/// Whether the command line moves the data folder (`--user-data-dir=`).
fn has_user_data_dir_switch(argv: &[String]) -> bool {
    argv.iter().any(|a| a.starts_with(USER_DATA_DIR_SWITCH))
}

// ---------------------------------------------------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOptions {
    pub mock: bool,
    pub windowed: bool,
    pub screenshot: Option<String>,
    /// Initial screen for the renderer in mock mode (home, library, detail, addgames, settings, settings-metadata,
    /// settings-streaming, search, empty, quickpanel).
    pub screen: Option<String>,
    /// More of the mock's query flags (`--mock-query=firststart=1&recomp=conflict`, `--mock-query=overlay=1`; see
    /// `playout_ui::api::mock::read_mock_flags`). Read only together with `--mock`.
    ///
    /// PORT-NOTE: new. The original's flags were typed into the address of the page a browser showed (`npm run dev:web`);
    /// here the page has no address, so without a switch the states behind them could not be looked at.
    pub mock_query: Option<String>,
    /// Diagnostic: scan every enabled source at startup and write a JSON report to this path (then quit unless
    /// --screenshot).
    pub scan_report: Option<String>,
    pub autostart: bool,
    /// `--art-bench`: the local-only cover probe of ARCHITECTURE.md §7 (no window; writes art-bench.json and exits).
    pub art_bench: bool,
}

pub fn parse_cli(argv: &[String]) -> CliOptions {
    let mut opts = CliOptions::default();
    for arg in argv {
        if arg == "--mock" {
            opts.mock = true;
        } else if arg == "--windowed" {
            opts.windowed = true;
        } else if arg == "--autostart" {
            opts.autostart = true;
        } else if arg == "--art-bench" {
            opts.art_bench = true;
        } else if let Some(value) = arg.strip_prefix("--screenshot=") {
            // An empty value (`--screenshot=`) counts as absent: the original tested these for truth.
            opts.screenshot = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = arg.strip_prefix("--screen=") {
            opts.screen = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = arg.strip_prefix("--mock-query=") {
            opts.mock_query = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = arg.strip_prefix("--scan=") {
            opts.scan_report = (!value.is_empty()).then(|| value.to_string());
        }
    }
    opts
}

/// How long the last-resort handler waits for the stores to be saved before it exits anyway.
const FATAL_SAVE_TIMEOUT_MS: u64 = 3000;
/// How long closing waits for one service to stop, and for one store file to be saved.
const CLOSE_STEP_TIMEOUT_MS: u64 = 15_000;
const CLOSE_SAVE_TIMEOUT_MS: u64 = 10_000;
/// The longest PlayOut waits for the closing saves before it quits anyway (one step 30 s + the final save pass).
const CLOSE_BACKSTOP_MS: u64 = 60_000;

/// The stores saved at closing and by [`fatal`], by the name the closing trace gives them.
pub type SavedStores = IndexMap<String, Arc<dyn FlushableStore>>;

/// The stores `fatal` saves before it exits (settings, library, sessions; set by [`start`] once they are loaded):
/// `Host::exit` runs no before-quit guard, so changes still waiting for their debounced write would be lost.
static FATAL_SAVE_STORES: LazyLock<Mutex<Option<SavedStores>>> = LazyLock::new(|| Mutex::new(None));
static FATAL_STARTED: AtomicBool = AtomicBool::new(false);

/// Last resort for an error nothing caught: log it, save the stores (best effort, a few seconds at most), tell the
/// user when a dialog is possible, exit non-zero.
pub fn fatal(context: &str, err: &anyhow::Error) {
    // `err.stack ?? err.message`: the whole chain of causes.
    let text = format!("{err:?}");
    // The logger itself may be what failed.
    let _ = catch_panic(|| {
        create_logger("main").error(&format!("{context}: {text}"));
    });
    // A second error while the first is saving or showing its dialog is only logged: the first one exits.
    if FATAL_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let host = crate::host::host();
    let context = context.to_string();
    let exit = move || {
        let shown = catch_panic(|| {
            if host.is_ready() {
                host.show_error_box(
                    &t_main("mainApp.cannotStart", None),
                    &format!("{context}: {text}"),
                );
            } else {
                eprintln!("{context}: {text}");
            }
        });
        let _ = shown;
        // exit, not quit: the before-quit flush guard may not be registered yet (or may be what failed).
        host.exit(1);
    };
    let stores = FATAL_SAVE_STORES.lock().clone();
    let Some(stores) = stores else {
        exit();
        return;
    };
    // Before the dialog, which blocks until it is dismissed. flush_stores never fails and is bounded.
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(async move {
                let _ = flush_stores(&stores, FATAL_SAVE_TIMEOUT_MS).await;
                exit();
            });
        }
        // No runtime on this thread (a panic on a thread of its own): one just for the saves.
        Err(_) => {
            std::thread::spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    runtime.block_on(async {
                        let _ = flush_stores(&stores, FATAL_SAVE_TIMEOUT_MS).await;
                    });
                }
                exit();
            });
        }
    }
}

/// `try / catch` around code that may panic: the hook of [`install_fatal_handlers`] leaves such a panic to the caller.
/// A plain `catch_unwind` would still end PlayOut (see `playout_shared::panics`).
pub use playout_shared::panics::{catch_panic, catch_panic_async, caught, finally, rethrow};

/// `task`; a panic in it goes on to whoever awaits it, without the panic hook.
async fn forward_panic<F: Future>(task: F) -> F::Output {
    match catch_panic_async(task).await {
        Ok(value) => value,
        // Unlike `panic!`, this does not run the hook.
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// `tokio::spawn` for a promise whose failure somebody handles: a panic in `task` is the handle's `JoinError`, and no
/// uncaught one. Only for a handle that is awaited, or whose failure means nothing.
pub fn spawn_awaited<F>(task: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(forward_panic(task))
}

/// [`spawn_awaited`] on a given runtime.
pub fn spawn_awaited_on<F>(runtime: &tokio::runtime::Handle, task: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime.spawn(forward_panic(task))
}

/// [`spawn_awaited`] for blocking work: `tokio::task::spawn_blocking`, with a panic in `work` left to whoever awaits it
/// (the original's asynchronous calls told a failure to their caller only).
pub fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> JoinHandle<T> {
    tokio::task::spawn_blocking(forward_blocking_panic(work))
}

/// `void task.catch((err) => log.error(err))` for a task that tells its own errors: a panic in it is logged and ends
/// this task only.
pub async fn log_panic(log: crate::logger::Logger, task: impl Future<Output = ()>) {
    if let Err(panic) = catch_panic_async(task).await {
        log.error(format!(
            "a background task broke off: {}",
            panic_text(&*panic)
        ));
    }
}

/// [`forward_panic`] for blocking work.
pub fn forward_blocking_panic<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    move || match catch_panic(work) {
        Ok(value) => value,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// `process.on('uncaughtException' / 'unhandledRejection')`: a panic nothing caught ends in [`fatal`]. (A task's
/// error is a `Result` in Rust and is handled where the task is awaited; what is left to catch is a panic.)
pub fn install_fatal_handlers() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);
        // Handled by a caller of `catch_panic`, not uncaught.
        if playout_shared::panics::is_caught() {
            return;
        }
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".to_string());
        let at = info
            .location()
            .map(|l| format!(" at {}:{}", l.file(), l.line()))
            .unwrap_or_default();
        fatal("uncaught exception", &anyhow!("{message}{at}"));
    }));
}

/// The running app's services, once [`run`] got through [`start`].
static APP: LazyLock<RwLock<Option<Arc<App>>>> = LazyLock::new(|| RwLock::new(None));

/// The running app (None before the start-up finished, and in a `--stream-launch` or `--art-bench` run).
pub fn app() -> Option<Arc<App>> {
    APP.read().clone()
}

/// The module body of `index.ts`: what runs when the process starts. The binary calls it once, on its tokio
/// runtime, after `set_host`.
pub async fn run() {
    install_fatal_handlers();
    let host = crate::host::host();
    register_media_scheme();

    let argv = host.command_line();
    // Started by the uninstaller: no window, no lock, no store (uninstall/mod.rs).
    if crate::uninstall::has_cleanup_flag(&argv) {
        let code = crate::uninstall::run_cleanup(&host, &argv).await;
        host.exit(code);
        return;
    }
    let cli = parse_cli(&argv);
    // Mock runs (screenshots, UI work) never read or write the user's real library, settings or logs. The
    // single-instance lock is keyed on userData, so this must happen before the lock is requested
    // (ARCHITECTURE.md 4.1).
    if cli.mock && !has_user_data_dir_switch(&argv) {
        host.set_path(
            PathName::UserData,
            &host.path(PathName::Temp).join("playout-mock"),
        );
    }

    // Shared by the app (which creates it) and the `--stream-launch` process (which reads it): both see this
    // userData.
    let stream_launch_token_file = host
        .user_data_dir()
        .join("streaming")
        .join("stream-launch.token");

    if has_stream_launch_flag(&argv) {
        // Sunshine's app command (Streaming, ARCHITECTURE.md §4.13): no window and no single-instance lock (the
        // running PlayOut holds it). Ask the running PlayOut to start the armed game over the pipe and block until
        // it ends, so Sunshine streams exactly as long as the game runs. After the userData switch above, so both
        // agree on the token.
        let code = run_stream_launch_client(
            &argv,
            StreamLaunchClientOptions {
                pipe_name: stream_launch_pipe_name(None),
                token_file: stream_launch_token_file,
                connect_timeout_ms: None,
                retry_ms: None,
                // PORT-NOTE: in development the original's exe was electron.exe, which needed the app folder as
                // its argument to be PlayOut. A Rust development build is PlayOut itself: it is started with no
                // argument. Packaged builds keep the client's own default (None), as before.
                start_app: if host.is_packaged() {
                    None
                } else {
                    Some(cl!(host => Arc::new(move || {
                        let mut command = std::process::Command::new(host.exe_path());
                        command
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null());
                        #[cfg(windows)]
                        {
                            use std::os::windows::process::CommandExt;
                            // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
                            command.creation_flags(0x0000_0008 | 0x0000_0200);
                        }
                        // A failed spawn is ignored, as the original's 'error' listener did.
                        let _ = command.spawn();
                    })))
                },
                log: None,
                sleep: None,
            },
        )
        .await;
        host.exit(code);
        return;
    }

    let got_lock = host.request_single_instance_lock();
    if !got_lock {
        host.quit();
        return;
    }
    match start(cli).await {
        Ok(app) => *APP.write() = app,
        Err(err) => fatal("startup failed", &err),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The app context
// ---------------------------------------------------------------------------------------------------------------

/// The services of a running PlayOut: what the original's `main` kept alive in its closures. Built by [`start`].
pub struct App {
    pub host: Arc<dyn Host>,
    pub cli: CliOptions,
    pub caps: HostCaps,
    pub user_data: PathBuf,
    pub diag: Arc<DiagLog>,
    pub memory_log: Arc<MemoryLog>,
    pub settings: Arc<SettingsStore>,
    pub library_store: Arc<LibraryStore>,
    pub sessions_store: Arc<SessionsStore>,
    pub events: Arc<EventBus>,
    pub library: Arc<LibraryService>,
    pub metadata_cloud: Arc<MetadataCloudService>,
    pub game_database: Arc<GameDatabaseService>,
    pub image_cache: Arc<ImageCache>,
    pub emulator_setup: Arc<EmulatorSetupService>,
    pub emulation: Arc<EmulationServiceWithCache>,
    pub providers: Arc<ProviderRegistry>,
    pub metadata: Arc<MetadataService>,
    pub ratings: Arc<ReviewScoresService>,
    pub local_players: Arc<LocalPlayersService>,
    pub steam_tags: Arc<SteamTagsService>,
    pub steam_screenshots: Arc<SteamScreenshotsService>,
    pub achievements: Arc<AchievementsService>,
    pub install_sizes: Arc<InstallSizeService>,
    pub scan: Arc<ScanService>,
    pub system: Arc<SystemService>,
    pub window: Arc<MainWindowHandle>,
    pub web_viewer: Arc<WebViewer>,
    pub close_to_tray: Arc<CloseToTray>,
    pub launcher: Arc<Launcher>,
    pub overlay: Arc<OverlaySuite>,
    pub sleep_wake: Arc<SleepWakeService>,
    pub controller_wake: Arc<ControllerWakeService>,
    pub peer_party: Arc<PeerPartyService>,
    pub peer_party_overlay: Arc<PeerPartyOverlay>,
    pub recomp: Arc<RecompService>,
    pub vr_mods: Arc<VrModsService>,
    pub ps3_updates: Arc<Ps3UpdateService>,
    pub install_queue: Arc<InstallQueue>,
    pub streaming: Arc<StreamingService>,
    pub accounts: Arc<AccountsService>,
    pub installs: Arc<InstallService>,
    pub steam_dlc: Arc<SteamDlcService>,
    pub upgrades: Arc<UpgradesService>,
    pub updates: Arc<UpdateService>,
    pub convert: Arc<ConvertService>,
    pub auto_trim: Arc<AutoTrimService>,
    pub local_delete: Arc<LocalDeleteService>,
    pub emulation_move: Arc<EmulationMoveService>,
    pub favorites_backup: Arc<FavoritesBackup>,
    pub friends: Arc<FriendsService>,
    pub pc_saves: Arc<PcSavesService>,
    pub auto_compress: Arc<AutoCompressService>,
    /// Absent in screenshot and scan runs, and without a main window.
    pub window_park: Option<Arc<WindowPark>>,
    /// The API the UI calls (`createHandlers`): what `registerIpc` exposed to the renderer.
    pub handlers: Arc<ApiHandlers>,
}

// --- the seams a few services take as interfaces of methods ----------------------------------------------------

/// The main window as the launcher and the streaming service use it.
impl WindowController for MainWindowHandle {
    fn minimize(&self) {
        MainWindowHandle::minimize(self);
    }

    fn restore(&self) {
        MainWindowHandle::restore(self);
    }

    fn is_minimized(&self) -> bool {
        MainWindowHandle::is_minimized(self)
    }

    fn is_focused(&self) -> Option<bool> {
        Some(MainWindowHandle::is_focused(self))
    }

    fn focus(&self) {
        MainWindowHandle::focus(self);
    }

    fn is_visible(&self) -> bool {
        MainWindowHandle::is_visible(self)
    }
}

/// The recompilation service's file and folder pickers, on the main window when there is one.
struct RecompDialogsImpl {
    window: Arc<MainWindowHandle>,
}

impl RecompDialogsImpl {
    /// One file or folder, or None when the dialog was closed without choosing.
    async fn pick_one(&self, options: OpenDialogOptions) -> Option<PathBuf> {
        let owner = self.window.get();
        let picked = show_open_dialog(owner.as_ref(), options).await.ok()?;
        if picked.canceled {
            return None;
        }
        picked.file_paths.into_iter().next()
    }
}

#[async_trait]
impl RecompDialogs for RecompDialogsImpl {
    async fn choose_file(&self, options: ChooseFileOptions) -> Option<PathBuf> {
        self.pick_one(OpenDialogOptions {
            title: Some(options.title),
            filters: options.filters.unwrap_or_default(),
            default_path: options.default_path.map(PathBuf::from),
            properties: vec![OpenDialogProperty::OpenFile],
            ..Default::default()
        })
        .await
    }

    async fn choose_folder(&self, title: &str) -> Option<PathBuf> {
        self.pick_one(OpenDialogOptions {
            title: Some(title.to_string()),
            properties: vec![OpenDialogProperty::OpenDirectory],
            ..Default::default()
        })
        .await
    }

    /// Import: the other launchers' folders, several at once.
    async fn choose_folders(&self, title: &str) -> Vec<PathBuf> {
        let owner = self.window.get();
        let options = OpenDialogOptions {
            title: Some(title.to_string()),
            properties: vec![
                OpenDialogProperty::OpenDirectory,
                OpenDialogProperty::MultiSelections,
            ],
            ..Default::default()
        };
        match show_open_dialog(owner.as_ref(), options).await {
            Ok(picked) if !picked.canceled => picked.file_paths,
            _ => Vec::new(),
        }
    }
}

/// An installed recompilation whose game is not in the library becomes a game of its own (and leaves with it).
struct RecompGamesImpl {
    library: Arc<LibraryService>,
    emulation: Arc<EmulationServiceWithCache>,
    metadata: Arc<MetadataService>,
    image_cache: Arc<ImageCache>,
    settings: Arc<SettingsStore>,
}

impl RecompGamesImpl {
    /// The recompilation's console is registered when the library does not know it yet.
    fn register_platform(&self, platform_id: &str) {
        let known: HashSet<String> = self.library.platforms().into_iter().map(|p| p.id).collect();
        let fresh: Vec<Platform> = self
            .emulation
            .platforms_for_systems(&[platform_id.to_string()])
            .into_iter()
            .filter(|p| !known.contains(&p.id))
            .collect();
        if !fresh.is_empty() {
            self.library.register_platforms(fresh);
        }
    }

    /// The art of the recompilation's catalog entries, as seeds for the metadata pipeline.
    fn seeds(
        game_id: &str,
        cover: &Option<String>,
        hero: &Option<String>,
        icon: &Option<String>,
    ) -> Vec<ArtSeed> {
        [
            (ArtKind::Cover, cover),
            (ArtKind::Hero, hero),
            (ArtKind::Icon, icon),
        ]
        .into_iter()
        .filter_map(|(kind, url)| {
            let url = url.as_ref().filter(|u| !u.is_empty())?;
            Some(ArtSeed {
                game_id: game_id.to_string(),
                kind,
                path: None,
                url: Some(url.clone()),
            })
        })
        .collect()
    }

    fn forget_art(&self, game_id: &str) {
        let image_cache = self.image_cache.clone();
        let game_id = game_id.to_string();
        detach(async move {
            let _ = image_cache.remove(&game_id, None, None).await;
        });
    }
}

impl RecompGames for RecompGamesImpl {
    fn add(&self, input: RecompGamesAddInput) -> Option<String> {
        let RecompGamesAddInput {
            title_key,
            title,
            platform_id,
            recomp,
            art,
        } = input;
        self.register_platform(&platform_id);
        let game = self.library.add_recomp_game(AddRecompGameInput {
            title_key,
            title,
            platform_id,
            recomp,
        })?;
        // Its art from the recompilation's catalog entries first; the scrapers fill the rest (as a scan's new game).
        let seeds = Self::seeds(&game.id, &art.cover, &art.hero, &art.icon);
        self.metadata.enqueue(
            &[game.id.clone()],
            Some(EnqueueOptions {
                seeds: Some(seeds),
                cover_only: Some(!self.settings.get().scrapers.auto_scrape),
                ..Default::default()
            }),
        );
        Some(game.id)
    }

    fn remove(&self, game_id: &str) {
        self.library.remove_game(game_id);
        self.forget_art(game_id);
    }

    fn absorb(&self, from_id: &str, into_id: &str) {
        if self.library.absorb_game(from_id, into_id) {
            self.forget_art(from_id);
        }
    }

    /// The browser's Add to library: the recompilation's own card, with the catalog's art.
    fn add_entry(&self, input: RecompGamesAddEntryInput) -> String {
        let RecompGamesAddEntryInput {
            recomp_id,
            title,
            platform_id,
            recomp,
            favorite,
            description,
            developer,
            art,
        } = input;
        self.register_platform(&platform_id);
        let game = self.library.add_recomp_entry_game(AddRecompEntryGameInput {
            recomp_id,
            title,
            platform_id,
            recomp,
            favorite,
            description,
            developer,
        });
        let seeds = Self::seeds(&game.id, &art.cover, &art.hero, &art.icon);
        if !seeds.is_empty() {
            self.metadata.enqueue(
                &[game.id.clone()],
                Some(EnqueueOptions {
                    seeds: Some(seeds),
                    cover_only: Some(true),
                    ..Default::default()
                }),
            );
        }
        game.id
    }

    /// A recompilation favourited in the browser: its card follows (as the user's own favourite).
    fn set_favorite(&self, game_id: &str, favorite: bool) {
        let _ = self.library.update_game(
            game_id,
            GameUserPatch {
                favorite: Some(favorite),
                ..Default::default()
            },
            Some(UpdateGameOptions {
                by_user: Some(true),
                ..Default::default()
            }),
        );
    }
}

/// "Delete the original disc image?": the file work and its guards are Delete from this PC's, which is created
/// after the recompilation service.
struct OriginalImageFilesImpl {
    local_delete: Late<Arc<LocalDeleteService>>,
}

impl OriginalImageFilesImpl {
    fn service(&self) -> anyhow::Result<Arc<LocalDeleteService>> {
        self.local_delete
            .get()
            .ok_or_else(|| anyhow!("Delete from this PC is not ready yet"))
    }
}

#[async_trait]
impl OriginalImageFiles for OriginalImageFilesImpl {
    async fn plan(&self, game_id: &str, options: ImagePlanOptions) -> anyhow::Result<ImagePlan> {
        self.service()?.image_plan(game_id, options).await
    }

    async fn trash(
        &self,
        game_id: &str,
        recomp_id: &str,
        options: ImagePlanOptions,
    ) -> anyhow::Result<ImageActionResult> {
        self.service()?
            .trash_image(game_id, recomp_id, options)
            .await
    }

    /// The game folder PlayOut unpacked for a setup program ("Delete the unpacked game folder").
    async fn folder_plan(&self, dir: &Path) -> anyhow::Result<UnpackedFolderPlan> {
        self.service()?.unpacked_folder_plan(dir).await
    }

    async fn trash_folder(&self, dir: &Path) -> anyhow::Result<ImageActionResult> {
        self.service()?.trash_unpacked_folder(dir).await
    }

    /// Delete moves them aside first while the recompilation is started to check it runs without them.
    async fn hold(
        &self,
        game_id: &str,
        recomp_id: &str,
        hold_id: &str,
        options: HoldImageOptions,
    ) -> anyhow::Result<HoldResult> {
        self.service()?
            .hold_image(game_id, recomp_id, hold_id, options)
            .await
    }

    async fn hold_folder(
        &self,
        dir: &Path,
        hold_id: &str,
        options: HoldFolderOptions,
    ) -> anyhow::Result<HoldResult> {
        self.service()?
            .hold_unpacked_folder(dir, hold_id, options)
            .await
    }

    async fn release(&self, entries: &[HeldEntry], hold_id: &str) -> anyhow::Result<HeldOutcome> {
        self.service()?.release_held(entries, hold_id).await
    }

    async fn restore(
        &self,
        entries: &[HeldEntry],
        hold_id: &str,
        card: Option<RestoreCard>,
    ) -> anyhow::Result<HeldOutcome> {
        self.service()?.restore_held(entries, hold_id, card).await
    }
}

/// The names of the programs running now, lower case (`tasklist`); None when Windows did not say.
async fn running_image_names() -> Option<HashSet<String>> {
    let result = run_process(
        "tasklist.exe",
        &["/FO".to_string(), "CSV".to_string(), "/NH".to_string()],
        Some(RunOptions {
            timeout_ms: Some(10_000),
            ..Default::default()
        }),
    )
    .await
    .ok()?;
    if result.code == Some(0) {
        Some(parse_tasklist(&result.stdout))
    } else {
        None
    }
}

/// A PowerShell script run as administrator, hidden (the sleep/wake, controller wake and firewall steps).
async fn run_elevated_script(script: &str) -> Option<i32> {
    run_elevated(
        "powershell.exe",
        &compressed_power_shell_args(script),
        None,
        RunElevatedOptions { hidden: Some(true) },
    )
    .await
}

/// `shell.openPath(path)` as the services take it: an error with Windows' text when the path could not be opened.
fn open_path_dep(
    host: &Arc<dyn Host>,
) -> Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync> {
    let host = host.clone();
    Arc::new(move |path: &Path| {
        let host = host.clone();
        let path = path.to_path_buf();
        async move { host.open_path(&path).await }.boxed()
    })
}

/// `shell.trashItem(path)` as the services take it.
fn trash_dep(
    host: &Arc<dyn Host>,
) -> Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync> {
    let host = host.clone();
    Arc::new(move |path: &Path| {
        let host = host.clone();
        let path = path.to_path_buf();
        async move { host.trash_item(&path).await }.boxed()
    })
}

/// `shell.openExternal(url)` as the services take it.
fn open_external_dep(
    host: &Arc<dyn Host>,
) -> Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync> {
    let host = host.clone();
    Arc::new(move |url: &str| {
        let host = host.clone();
        let url = url.to_string();
        async move { host.open_external(&url).await }.boxed()
    })
}

/// `runElevated('powershell.exe', compressedPowerShellArgs(script), undefined, { hidden: true })` as a dependency.
fn run_elevated_script_dep() -> Arc<dyn Fn(&str) -> BoxFuture<'static, Option<i32>> + Send + Sync> {
    Arc::new(|script: &str| {
        let script = script.to_string();
        async move { run_elevated_script(&script).await }.boxed()
    })
}

/// `() => runningImageNames()` as a dependency.
fn running_images_dep() -> Arc<dyn Fn() -> BoxFuture<'static, Option<HashSet<String>>> + Send + Sync>
{
    Arc::new(|| running_image_names().boxed())
}

// ---------------------------------------------------------------------------------------------------------------
// main()
// ---------------------------------------------------------------------------------------------------------------

/// The original's `main(cli)`: the start-up sequence. `Ok(None)`: the run ended by itself (`--art-bench`).
pub async fn start(cli: CliOptions) -> anyhow::Result<Option<Arc<App>>> {
    let host = crate::host::host();
    let argv = host.command_line();
    // What this system's build offers (shared host_platform): the Windows-only services below are created (the API
    // handlers hold them) but never started elsewhere.
    let caps = host_caps(host_platform_of_node(if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }));
    init_logger();
    let log = create_logger("main");
    log.info(&format!(
        "PlayOut {} starting ({}) {:?}",
        host.version(),
        if host.is_packaged() {
            "packaged"
        } else {
            "dev"
        },
        cli
    ));
    // Screenshots are captured in device pixels: a 1:1 scale factor makes the 1920x1080 window exactly 1920x1080 px.
    if cli.screenshot.is_some() {
        host.append_switch("force-device-scale-factor", Some("1"));
    }

    host.when_ready().await;
    host.set_app_user_model_id(APP_USER_MODEL_ID);
    // `optimizer.watchWindowShortcuts(window)` on every new window: nothing to call, the binary builds its web views
    // without reload and zoom accelerators (host.rs).

    let user_data = host.path(PathName::UserData);
    let resources_dir = host.resources_dir().join("systems");
    // logs/install-size.log: the install-size scan step by step, store files that will not save, and any freeze of
    // this process. Written line by line to disk, so it holds up even when the app has to be killed.
    let diag = Arc::new(create_diag_log(
        user_data.join("logs").join("install-size.log"),
    ));
    diag.line(&format!(
        "--- PlayOut {} started; data folder {}; regular log {}",
        host.version(),
        user_data.display(),
        log_file_path()
            .map(|p| text(Path::new(&p)))
            .unwrap_or_else(|| "unavailable".to_string())
    ));
    // Warnings, errors and any trouble writing the regular log also land here (logger.rs).
    mirror_log_to(cl!(diag => move |line: &str| diag.line(&format!("log: {line}"))));
    on_store_write_trace(Some(
        cl!(diag => Arc::new(move |line: &str| diag.line(line))),
    ));
    // Alive every minute: a log that stops without "closing" means PlayOut froze or was killed there.
    set_interval(60_000, cl!(diag => move || diag.line("alive")));
    let _ = host
        .state()
        .subscribe(cl!(diag => Arc::new(move |event: &HostEvent| {
            if matches!(event, HostEvent::WillQuit) {
                diag.line("--- closing");
            }
        })));
    on_store_write_error(Some(
        cl!(diag => Arc::new(move |file: &Path, err: &anyhow::Error| {
            diag.line(&format!("store write failed: {}: {err:#}", file.display()));
        })),
    ));
    // A frozen process stops everything (scans, saves, the window): measured as timer lateness.
    {
        let mut last_tick = now_ms();
        set_interval(
            1000,
            cl!(diag => move || {
                let now = now_ms();
                let late = now - last_tick - 1000;
                if late > 2000 {
                    diag.line(&format!(
                        "main process was frozen for {:.1} s",
                        late as f64 / 1000.0
                    ));
                }
                last_tick = now;
            }),
        );
    }
    // Temp files earlier runs left mid-write (one per store per close cut short; the library's up to 55 MB each):
    // removed once, a little after the start so it never slows it. Never the running pid's.
    set_timeout(
        20_000,
        cl!(diag, user_data => move || {
            detach(async move {
                let swept = sweep_orphan_tmp_files(&user_data, TmpSweepOptions::default()).await;
                if swept.removed > 0 {
                    diag.line(&format!(
                        "removed {} leftover temp files ({:.1} MB)",
                        swept.removed,
                        swept.bytes as f64 / (1024.0 * 1024.0)
                    ));
                }
            });
        }),
    );
    // Nucleus Co-op was removed: its handler pack and engine folder (<userData>\coop) and the instance folders it
    // made on other drives go to the Recycle Bin once (store/coop_leftovers.rs), a little after the start.
    if !cli.mock {
        set_timeout(
            25_000,
            cl!(host, user_data => move || {
                detach(async move {
                    let coop_log = create_logger("coop-removed");
                    // `remove_coop_leftovers` never fails (what could not be moved is in its result and its log),
                    // so the original's `.catch` has nothing left to report.
                    let drive_roots = windows_drive_roots(None).await;
                    let _ = remove_coop_leftovers(CoopLeftoversDeps {
                        user_data,
                        drive_roots,
                        trash_item: Arc::new(move |path: PathBuf| {
                            let host = host.clone();
                            Box::pin(async move { host.trash_item(&path).await })
                        }),
                        log: CoopLeftoversLog {
                            info: cl!(coop_log => Arc::new(move |text: &str| coop_log.info(text))),
                            warn: cl!(coop_log => Arc::new(move |text: &str| coop_log.warn(text))),
                        },
                    })
                    .await;
                });
            }),
        );
    }
    // logs/memory.log: PlayOut's own processes' memory every 5 minutes and when a game starts or ends
    // (memory_log.rs).
    let memory_log = Arc::new(start_memory_log(MemoryLogDeps {
        log: create_diag_log(user_data.join("logs").join("memory.log")),
        metrics: cl!(host => Box::new(move || {
            host.app_metrics().into_iter().map(Into::into).collect()
        })),
        // NOT-PORTED: `process.memoryUsage()`'s V8 heap figures (heapUsed, heapTotal, external). There is no
        // JavaScript heap in the Rust process: the resident size is reported and the three heap figures are 0.
        usage: Box::new(|| {
            let rss_bytes = crate::host::os::own_process_memory()
                .map(|(working_set, _)| working_set)
                .unwrap_or(0);
            MemoryUsage {
                rss: rss_bytes,
                heap_used: 0,
                heap_total: 0,
                external: 0,
            }
        }),
        labels: Some(cl!(host => Box::new(move || {
            let contents: Vec<RendererInfo> = host
                .web_contents_info()
                .into_iter()
                .filter(|wc| !host.is_destroyed(wc.window))
                .map(|wc| RendererInfo {
                    pid: wc.pid,
                    url: wc.url,
                    r#type: wc.r#type,
                })
                .collect();
            renderer_labels(&contents, |url: &str| is_app_url(Some(url), None))
        }))),
        interval_ms: None,
    }));

    // --- stores ---------------------------------------------------------------
    // PlayOut's first start on this PC: no settings file yet (it offers to pair with a host found on the network).
    let first_start = tokio::fs::metadata(user_data.join("settings.json"))
        .await
        .is_err();
    let settings = Arc::new(SettingsStore::new(user_data.join("settings.json")));
    let library_store = Arc::new(LibraryStore::new(user_data.join("library.json")));
    let sessions_store = Arc::new(SessionsStore::new(user_data.join("sessions.json")));
    let (settings_loaded, library_loaded, sessions_loaded) =
        tokio::join!(settings.load(), library_store.load(), sessions_store.load());
    settings_loaded.context("settings.json could not be read")?;
    library_loaded.context("library.json could not be read")?;
    sessions_loaded.context("sessions.json could not be read")?;
    // Saved at closing, and by the last-resort error handler (only once loaded: never defaults over a real file).
    let saved_stores: Arc<Mutex<SavedStores>> = Arc::new(Mutex::new(SavedStores::new()));
    {
        let mut stores = saved_stores.lock();
        stores.insert(
            "settings".to_string(),
            settings.clone() as Arc<dyn FlushableStore>,
        );
        stores.insert(
            "library".to_string(),
            library_store.clone() as Arc<dyn FlushableStore>,
        );
        stores.insert(
            "sessions".to_string(),
            sessions_store.clone() as Arc<dyn FlushableStore>,
        );
        *FATAL_SAVE_STORES.lock() = Some(stores.clone());
    }
    // A new install's Emulation folder is Documents\Emulation (made below, with ensure_default_emulation_dir):
    // outside the install and data folders, so an uninstall never takes it. One already there (a reinstall) is
    // adopted as it is, with the favourites file in it. Existing installs keep theirs (never moved silently).
    let documents = host.path(PathName::Documents);
    let documents_emulation = documents_emulation_dir(&documents);
    if !cli.mock {
        set_documents_on_first_start(SetDocumentsOnFirstStartOptions {
            first_start,
            settings: settings.clone(),
            documents_default: documents_emulation.clone(),
        });
    }
    // The ROM folder is always the Emulation folder's roms folder: set now (before any scan reads it) and kept so.
    let _ = keep_roms_root_in_sync(RomsRootSyncDeps {
        settings: settings.clone(),
        user_data: user_data.clone(),
    });
    // PlayOut's language (Settings > System > Language): picked from Steam's or Windows' on the first start, before
    // any window or main-side text needs it.
    setup_language(&*settings, None, None).await;

    // --- services -------------------------------------------------------------
    // Events reach the main window and the overlay only (the account sign-in windows must not receive them); the
    // windows are created further down, so the broadcast looks them up on every emit.
    let main_window: Late<Arc<MainWindowHandle>> = Late::new();
    let overlay_suite: Late<Arc<OverlaySuite>> = Late::new();
    // The main window parked (window_park.rs): its page is unloaded, so it gets no events until the page is back.
    let window_park: Late<Arc<WindowPark>> = Late::new();
    let events = Arc::new(EventBus::new(Some(
        create_renderer_broadcast(
            Some(cl!(main_window, overlay_suite => Arc::new(move || {
                let overlay = overlay_suite.get();
                BroadcastTargets::from(vec![
                    main_window.get().and_then(|w| w.get()),
                    overlay.as_ref().and_then(|o| o.overlay_window()),
                    // The in-game overlay's offscreen page (overlay=1&ingame=1) follows the same events.
                    overlay.as_ref().and_then(|o| o.ingame_window()),
                ])
            }))),
            Some(cl!(main_window, window_park => Arc::new(move || {
                if window_park.get().is_some_and(|park| park.excluded()) {
                    main_window.get().and_then(|w| w.get())
                } else {
                    None
                }
            }))),
        )
        .await,
    )));
    let library = Arc::new(LibraryService::new(
        library_store.clone(),
        sessions_store.clone(),
        events.clone(),
    ));
    // The metadata cloud's corrections, laid over the scraped metadata of every game shown (shared metadata_edit).
    // The metadata cloud service (metadata_cloud) fills it from all.json and publishes / suggests the user's own
    // edits through the library's metadata-edited hook.
    let metadata_cloud = Arc::new(MetadataCloudOverlay::new());
    library.set_cloud_overlay(metadata_cloud.clone());
    // The user's edits of a paired host's games (they have no record here), laid over the hosts' metadata.
    let remote_edits_store = Arc::new(remote_edits_json_store(
        &user_data.join("remote-metadata-edits.json"),
    ));
    // A file that could not be read is left alone (never written over with an empty one); host games are not
    // editable then.
    let remote_edits_loaded = match remote_edits_store.load().await {
        Ok(_) => true,
        Err(err) => {
            log.warn(&format!(
                "remote metadata edits: could not read them: {err:#}"
            ));
            false
        }
    };
    if remote_edits_loaded {
        library.set_remote_metadata_edits(Arc::new(RemoteMetadataEdits::new(
            remote_edits_store.clone(),
        )));
        let mut stores = saved_stores.lock();
        stores.insert(
            "remote metadata edits".to_string(),
            remote_edits_store.clone() as Arc<dyn FlushableStore>,
        );
        // PORT-NOTE: the original shared one object between the closing saves and `fatal`; the copy `fatal` reads
        // is brought up to date here so it saves this store too.
        *FATAL_SAVE_STORES.lock() = Some(stores.clone());
    }
    let metadata_cloud_service = Arc::new(MetadataCloudService::new(MetadataCloudDeps {
        dir: user_data.join("metadata-cloud"),
        overlay: metadata_cloud.clone(),
        library: library.clone(),
        events: events.clone(),
        log: create_logger("metadata-cloud"),
        app_version: host.version(),
        fetch: None,
        crypto: None,
        now: None,
        all_json_url: None,
        debounce_ms: None,
    }));
    detach(cl!(metadata_cloud_service, log => async move {
        if let Err(err) = metadata_cloud_service.start().await {
            log.warn(&format!("metadata cloud: could not start: {err:#}"));
        }
    }));
    // The PlayOut database (game_database): each game's facts, read before the scrapers; the games it lacks are
    // contributed through the metadata cloud's relay with its anonymous install id.
    let game_database = Arc::new(GameDatabaseService::new(GameDatabaseDeps {
        dir: user_data.join("game-database"),
        library: library.clone(),
        settings: settings.clone(),
        relay: metadata_cloud_service.clone(),
        app_version: host.version(),
        log: create_logger("game-database"),
        fetch: None,
        now: None,
        raw_base: None,
        debounce_ms: None,
        lookup_timeout_ms: None,
    }));
    detach(cl!(game_database, log => async move {
        if let Err(err) = game_database.start().await {
            log.warn(&format!("game database: could not start: {err:#}"));
        }
    }));
    let image_cache = Arc::new(create_image_cache(CreateImageCacheDeps {
        dir: user_data.join("media"),
        log: create_logger("image-cache"),
    }));
    // media://remote/... (a paired host's art) is answered by the streaming service, created further down.
    let remote_media: Late<RemoteMediaResolver> = Late::new();
    let remote_media_resolver: RemoteMediaResolver = cl!(remote_media => Arc::new(
        move |host_id: String, host_game_id: String, kind: String, rev: Option<String>| {
            let resolver = remote_media.get();
            async move {
                match resolver {
                    Some(resolve) => resolve(host_id, host_game_id, kind, rev).await,
                    None => Ok(None),
                }
            }
            .boxed()
        }
    ));
    install_media_protocol(
        cl!(image_cache => move |url_path: &str| image_cache.resolve(url_path)),
        Some(remote_media_resolver),
    );
    if cli.art_bench {
        // The probe refuses the real user-data folder: it merges thousands of owned records into library.json.
        if !has_user_data_dir_switch(&argv) {
            return Err(anyhow!(
                "--art-bench needs --user-data-dir=<throw-away folder>"
            ));
        }
        run_art_bench(ArtBenchDeps {
            settings: settings.clone(),
            library: library.clone(),
            image_cache: image_cache.clone(),
            events: events.clone(),
            resources_dir: resources_dir.clone(),
            user_data: user_data.clone(),
            log: create_logger("art-bench"),
        })
        .await?;
        tokio::join!(
            settings.flush(),
            library_store.flush(),
            sessions_store.flush()
        );
        host.exit(0);
        return Ok(None);
    }
    // The emulators PlayOut downloads and sets up itself (docs/emulator-setup.md); the resolver finds them first.
    // An installed PlayOut whose folder the user moved since its last start (the folder is portable): the paths
    // saved inside the old folder follow. Dev and portable runs (same userData) are never installs: they record
    // nothing. (The moved-folder bookkeeping belongs to the Windows installer: its registry entry and install
    // folder.)
    let installed = cfg!(windows)
        && host.is_packaged()
        && std::env::var_os("PORTABLE_EXECUTABLE_DIR").is_none_or(|v| v.is_empty())
        && !crate::util::paths::has_portable_marker(&host.exe_path());
    let exe_dir_now: PathBuf = resolve_paths().exe_dir;
    let local_app_data: PathBuf = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| host.path(PathName::Home).join("AppData").join("Local"));
    let install_move: InstallMove = if installed {
        read_install_move(&exe_dir_now, &user_data, &local_app_data)
    } else {
        InstallMove {
            moved: false,
            rebase_from: Vec::new(),
        }
    };
    if installed {
        record_install_move(&exe_dir_now, &user_data);
        // The installer installs updates (and a setup run by hand) into this folder, wherever the user moved it.
        remember_install_dir(
            &exe_dir_now,
            cl!(log => move |msg: &str| log.warn(msg)),
            None,
        );
    }
    if install_move.moved && !install_move.rebase_from.is_empty() {
        log.info(&format!(
            "PlayOut runs from {}; before: {}",
            exe_dir_now.display(),
            install_move
                .rebase_from
                .iter()
                .map(|p| text(Path::new(p)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        // Launch at login names PlayOut.exe by its path: the entry is written again for this folder.
        if settings.get().system.launch_at_login {
            if let Err(err) = host.set_login_item_settings(&LoginItemSettings {
                open_at_login: true,
                path: Some(PathBuf::from(login_item_path())),
                args: vec!["--autostart".to_string()],
            }) {
                log.warn(&format!(
                    "setLoginItemSettings after the move failed: {err}"
                ));
            }
        }
    }
    let previous_exe_dirs = install_move.rebase_from.clone();
    let emulation_late: Late<Arc<EmulationServiceWithCache>> = Late::new();
    let scan_late: Late<Arc<ScanService>> = Late::new();
    let launcher_ref: Late<Arc<Launcher>> = Late::new();
    let emulator_setup = Arc::new(create_emulator_setup_service(EmulatorSetupDeps {
        settings: settings.clone(),
        user_data: user_data.clone(),
        exe_dir: resolve_paths().exe_dir,
        previous_exe_dirs: Some(previous_exe_dirs.clone()),
        emit: cl!(events => Arc::new(move |progress: EmulatorSetupProgress| {
            events.emit(PlayOutEvent::EmulatorSetupProgress(progress))
        })),
        log: create_logger("emulator-setup"),
        on_installed: Some(cl!(emulation_late => Arc::new(move || {
            if let Some(emulation) = emulation_late.get() {
                emulation.invalidate_emulators();
            }
        }))),
        on_ps3_games_moved: Some(cl!(scan_late => Arc::new(move || {
            let Some(scan) = scan_late.get() else {
                return;
            };
            detach(async move {
                // The first run may join a scan that looked before the games were moved.
                for _ in 0..2 {
                    let _ = scan.run(Some(vec![SourceId::Rom]), None).await;
                }
            });
        }))),
        // The PCSX2 game list pre-warm: the library's PS2 games that start in PCSX2 (standalone), never while a
        // game runs.
        is_game_running: Some(cl!(launcher_ref => Arc::new(move || {
            launcher_ref.get().is_some_and(|l| l.running().is_some())
        }))),
        pcsx2_roms: Some(cl!(emulation_late, settings, library => Arc::new(move || {
            let Some(emulation) = emulation_late.get() else {
                return Vec::new();
            };
            let Some(system) = emulation.find_system("ps2") else {
                return Vec::new();
            };
            let current = settings.get();
            library
                .games()
                .into_iter()
                .filter_map(|g| {
                    let LaunchSpec::Emulator {
                        system_id,
                        rom_path: launch_rom,
                        ..
                    } = &g.launch
                    else {
                        return None;
                    };
                    if system_id != "ps2" {
                        return None;
                    }
                    // The command a launch picks (the game's choice, the scan's, the system's preferred, the
                    // default). A card kept for its recompilation (Game.rom_removed) has no ROM file.
                    let rom = if g.rom_removed.is_some() {
                        String::new()
                    } else {
                        g.rom_path.clone().unwrap_or_else(|| launch_rom.clone())
                    };
                    (!rom.is_empty() && launches_with(&system, &g, &current, "PCSX2"))
                        .then_some(rom)
                })
                .collect()
        }))),
        catalog: None,
        fetch: None,
        run: None,
        run_elevated: None,
        read_registry: None,
        modules: None,
        concurrency: None,
        presets: None,
        presets_version: None,
        configure_version_of: None,
        start_hidden: None,
        refresh_ryujinx_controllers: None,
        before_launch_timeout_ms: None,
        sleep: None,
        debounce_ms: None,
        progress_interval_ms: None,
        now: None,
        program_files_dirs: None,
        is_pid_alive: None,
        prewarm_delay_ms: None,
        prewarm_scan_timeout_ms: None,
        restore_check_ms: None,
    }));
    let emulation = Arc::new(create_emulation_service(EmulationServiceDeps {
        settings: settings.clone(),
        resources_dir: resources_dir.clone(),
        log: create_logger("emulation"),
        managed: Some(
            cl!(emulator_setup => Arc::new(move |id: &str| emulator_setup.managed_exe(id))),
        ),
    })?);
    emulation_late.set(emulation.clone());
    let providers = Arc::new(create_providers(ProviderDeps {
        library: library.clone(),
        emulation: emulation.clone(),
        settings: settings.clone(),
        log: create_logger("providers"),
    }));
    // Twitch's refusal of the IGDB credentials, from the last run too (a hash only): no IGDB request with them.
    IGDB_LOGIN.attach(
        &user_data.join(IGDB_LOGIN_FILE),
        create_logger("scrapers:igdb"),
    );
    let metadata = Arc::new(create_metadata_service(
        MetadataDeps {
            settings: settings.clone(),
            library: library.clone(),
            image_cache: image_cache.clone(),
            events: events.clone(),
            resources_dir: resources_dir.clone(),
            log: create_logger("metadata"),
            game_database: Some(game_database.clone()),
        },
        MetadataServiceOptions::default(),
    ));
    // Review scores in the background (ROM games: Game Mag Ratings' Final Score first; Steam's, else IGDB's while
    // its credentials are set): after the startup scan, whenever games arrive or get their titles, and when the
    // IGDB credentials change.
    let ratings = Arc::new(create_review_scores(ReviewScoresDeps {
        library: library.clone(),
        settings: settings.clone(),
        log: create_logger("review-scores"),
        on_progress: Some(cl!(events => Arc::new(move |progress: RatingsProgress| {
            events.emit(PlayOutEvent::RatingsProgress(progress))
        }))),
        // "Refresh all metadata" reads every IGDB score again, also after a restart.
        state_file: Some(user_data.join("review-scores.json")),
        // Game Mag Ratings' data file (downloaded only when ROM games need it, revalidated at most once a day).
        gmr: Some(Arc::new(create_gmr_source(GmrSourceDeps {
            dir: user_data.join("gmr-cache"),
            log: create_logger("gmr"),
            fetch: None,
            now: None,
        }))),
        steam_reviews: None,
        query: None,
        is_configured: None,
        login_rejected: None,
        now: None,
        sleep: None,
    }));
    // How many players each game takes, from LaunchBox's public database (downloaded once a month): after the
    // startup scan and whenever games arrive or get their titles.
    let local_players = Arc::new(create_local_players(LocalPlayersDeps {
        library: library.clone(),
        data_dir: user_data.clone(),
        log: create_logger("launchbox-players"),
        on_progress: Some(cl!(events => Arc::new(move |progress: PlayersProgress| {
            events.emit(PlayOutEvent::PlayersProgress(progress))
        }))),
        on_changed: Some(cl!(events => Arc::new(move |game_ids: Vec<String>| {
            events.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                reason: LibraryChangedReason::Metadata,
                game_ids: Some(game_ids),
                moved_to: None,
            }))
        }))),
        download: None,
        now: None,
    }));
    // Steam user tags in the background, on the same occasions (and when they are switched on).
    let steam_tags = Arc::new(create_steam_tags(SteamTagsDeps {
        library: library.clone(),
        settings: settings.clone(),
        log: create_logger("steam-tags"),
        fetch_tag_names: None,
        fetch_tag_ids: None,
        find_app_id: None,
        search_wait: None,
        now: None,
        sleep: None,
    }));
    // Steam games' store screenshots (the game page's row): the list and each thumbnail, downloaded in the
    // background.
    let steam_screenshots = Arc::new(create_steam_screenshots(SteamScreenshotsDeps {
        library: library.clone(),
        image_cache: image_cache.clone(),
        emit: cl!(events => Arc::new(move |progress: ScreenshotsProgress| {
            events.emit(PlayOutEvent::ScreenshotsProgress(progress))
        })),
        on_saved: Some(cl!(events => Arc::new(
            move |game_id: &str, items: Vec<SteamScreenshot>| {
                events.emit(PlayOutEvent::SteamScreenshotsUpdated(
                    SteamScreenshotsUpdatedPayload {
                        game_id: game_id.to_string(),
                        items,
                    },
                ))
            }
        ))),
        mirror: Some(Arc::new(create_screenshot_mirror(ScreenshotMirrorDeps {
            log: create_logger("screenshot-mirror"),
            folder_id: None,
            fetch_text: None,
            now: None,
        }))),
        log: create_logger("steam-screenshots"),
        load_details: None,
        now: None,
    }));
    let streaming_late: Late<Arc<StreamingService>> = Late::new();
    {
        let igdb_key = Arc::new(Mutex::new(igdb_credentials_key(&settings.get())));
        // The IGDB row of Settings › Metadata and the once-a-run toast follow the refusal; credentials that work
        // again (a token, or Settings' check of the same ones) read the review scores the refusal left out.
        let igdb_was_rejected = Arc::new(AtomicBool::new(
            IGDB_SCRAPER.login_rejected(&settings.get()),
        ));
        let igdb_clearing = Arc::new(AtomicBool::new(false));
        let _ = IGDB_LOGIN.on_change(
            cl!(settings, events, ratings, igdb_was_rejected, igdb_clearing => move || {
                let rejected = IGDB_SCRAPER.login_rejected(&settings.get());
                events.emit(PlayOutEvent::IgdbLogin(IgdbLoginStatus { rejected }));
                if igdb_was_rejected.load(Ordering::SeqCst)
                    && !rejected
                    && !igdb_clearing.load(Ordering::SeqCst)
                {
                    create_logger("review-scores").info(
                        "IGDB accepts the credentials again: reading the review scores of games without one",
                    );
                    ratings.igdb_accepted();
                }
                igdb_was_rejected.store(rejected, Ordering::SeqCst);
            }),
        );
        let igdb_settled = Arc::new(when_credentials_settle(
            cl!(ratings, streaming_late => move || {
                create_logger("review-scores").info(
                    "the IGDB credentials changed: reading the review scores of games without one",
                );
                ratings.kick();
                // The paired hosts get the new login (streaming/igdb_login_sync.rs; the newest working one wins on
                // every PC).
                if let Some(streaming) = streaming_late.get() {
                    streaming.igdb_login_changed();
                }
            }),
            None,
        ));
        let _ = host
            .state()
            .subscribe(cl!(igdb_settled => Arc::new(move |event: &HostEvent| {
                if matches!(event, HostEvent::WillQuit) {
                    igdb_settled.dispose();
                }
            })));
        let tags_on = Arc::new(AtomicBool::new(settings.get().scrapers.steam_tags.enabled));
        let database_on = Arc::new(AtomicBool::new(
            settings.get().scrapers.game_database.enabled,
        ));
        let _ = settings.on_change(cl!(steam_tags, game_database, igdb_settled => move |next| {
            let key = igdb_credentials_key(next);
            let changed = {
                let mut current = igdb_key.lock();
                if *current != key {
                    *current = key;
                    true
                } else {
                    false
                }
            };
            if changed {
                // New credentials: a refusal of the old ones is lifted; the next IGDB request (this pass's) tries
                // them.
                igdb_clearing.store(true, Ordering::SeqCst);
                IGDB_LOGIN.clear();
                igdb_clearing.store(false, Ordering::SeqCst);
                // The review scores are read once both fields have been saved (Settings saves one field at a
                // time).
                igdb_settled.changed();
            }
            let tags = next.scrapers.steam_tags.enabled;
            if tags != tags_on.swap(tags, Ordering::SeqCst) && tags {
                steam_tags.kick();
            }
            let database = next.scrapers.game_database.enabled;
            if database != database_on.swap(database, Ordering::SeqCst) && database {
                detach(cl!(game_database => async move {
                    let _ = game_database.prefetch().await;
                }));
            }
        }));
    }
    // A SteamGridDB / ScreenScraper / IGDB / TheGamesDB key saved where none was: the games without a cover (and
    // the rest of the missing art) are looked at once, as "Refresh missing" would. The set-up sources are
    // remembered in userData/missing-art.json (ids only), so a key saved before an update or just before a quit
    // gets its pass at the next start (a little after the metadata resume pass); nothing runs at a start where
    // nothing changed.
    {
        let art_keys = create_logger("missing-art");
        let art_scrapers: Vec<Arc<dyn Scraper>> = vec![
            STEAM_GRID_DB_SCRAPER.clone(),
            SCREEN_SCRAPER_SCRAPER.clone(),
            IGDB_SCRAPER.clone(),
            THE_GAMES_DB_SCRAPER.clone(),
        ];
        let art_sources_file = user_data.join(ART_SOURCES_FILE);
        // The watcher's saves wait for the start-up check, which must compare against the previous run's list.
        let art_startup_checked = Arc::new(AtomicBool::new(false));
        let save_art_list = cl!(art_startup_checked, art_sources_file, art_keys => move |ids: Vec<String>| {
            if !art_startup_checked.load(Ordering::SeqCst) {
                return;
            }
            detach(cl!(art_sources_file, art_keys => async move {
                if let Err(err) = save_art_sources(&art_sources_file, &ids).await {
                    art_keys.warn(&format!("saving the art sources failed: {err:#}"));
                }
            }));
        });
        let _ = watch_art_keys(ArtKeyWatchDeps {
            settings: settings.clone(),
            scrapers: art_scrapers.clone(),
            log: art_keys.clone(),
            run: cl!(library, metadata, art_keys => Arc::new(move || {
                queue_missing(
                    &library,
                    &metadata,
                    &art_keys,
                    "art source added",
                    QueueMissingOptions::default(),
                );
            })),
            delay_ms: None,
            save: Some(Arc::new(save_art_list)),
        });
        // The metadata resume pass (10 s) may already have retried some cover-less games; the start-up pass skips
        // those.
        let art_started_at = now_ms();
        set_timeout(
            ART_STARTUP_CHECK_MS,
            cl!(settings, library, metadata, art_keys => move || {
                detach(async move {
                    let checked = check_art_sources_since_last_run(ArtSourcesStartupDeps {
                        file: art_sources_file,
                        settings: settings.clone(),
                        scrapers: art_scrapers,
                        library: library.clone(),
                        log: art_keys.clone(),
                        run: cl!(library, metadata, art_keys => Arc::new(move || {
                            queue_missing(
                                &library,
                                &metadata,
                                &art_keys,
                                "art source set up since last run",
                                QueueMissingOptions {
                                    skip_tried_since: Some(art_started_at),
                                },
                            );
                        })),
                    })
                    .await;
                    if let Err(err) = checked {
                        art_keys.warn(&format!(
                            "the start-up art source check failed: {err:#}"
                        ));
                    }
                    art_startup_checked.store(true, Ordering::SeqCst);
                });
            }),
        );
    }
    configure_retro_achievements(ConfigureRetroAchievementsOptions {
        user_agent: format!("PlayOut/{}", host.version()),
    });
    let achievements = Arc::new(create_achievements_service(
        AchievementsDeps {
            settings: settings.clone(),
            library: library.clone(),
            events: events.clone(),
            cache_dir: user_data.join("retroachievements"),
            log: create_logger("achievements"),
            // The Steam scan holds its requests while a game runs; the session's end picks it up again.
            game_running: Some(cl!(launcher_ref => Arc::new(move || {
                launcher_ref.get().is_some_and(|l| l.running().is_some())
            }))),
            // ROM hashes are worked out for the paired clients only while this PC hosts (Settings > Streaming).
            hash_for_clients: Some(
                cl!(settings => Arc::new(move || settings.get().streaming.host_enabled)),
            ),
        },
        Some(AchievementsOptions::default()),
    ));
    let recomp_late: Late<Arc<RecompService>> = Late::new();
    let install_sizes = Arc::new(create_install_size_service(
        InstallSizeDeps {
            library: library.clone(),
            cache_file: Some(user_data.join("install-sizes.json")),
            events: Some(events.clone()),
            trace: Some(diag.clone()),
            log: create_logger("install-size"),
            // Games played from their recompilation are sized by its folder (the recompilation service starts
            // later).
            recomp_dir: Some(cl!(recomp_late => Arc::new(move |id: &str| {
                let recomp = recomp_late.get();
                let id = id.to_string();
                async move {
                    match recomp {
                        // Unknown (the manifest could not be read) is not "not installed": the size is kept.
                        Some(recomp) => recomp.try_installed_dir(&id).await.ok(),
                        None => None,
                    }
                }
                .boxed()
            }))),
        },
        InstallSizeOptions::default(),
    ));
    let scan = Arc::new(create_scan_service(ScanDeps {
        providers: providers.clone(),
        library: library.clone(),
        settings: settings.clone(),
        events: events.clone(),
        metadata: metadata.clone(),
        resources_dir: resources_dir.clone(),
        log: create_logger("scan"),
        is_directory: None,
    }));
    scan_late.set(scan.clone());
    let system = Arc::new(create_system_service(SystemServiceOptions::new(
        create_logger("system"),
    )));

    // --- window ---------------------------------------------------------------
    let window = Arc::new(create_main_window(MainWindowOptions {
        start_fullscreen: settings.get().ui.start_fullscreen
            && !cli.windowed
            && cli.screenshot.is_none(),
        query: {
            let mut query: IndexMap<String, String> = IndexMap::new();
            if cli.mock {
                query.insert("mock".to_string(), "1".to_string());
                for (name, value) in
                    url::form_urlencoded::parse(cli.mock_query.as_deref().unwrap_or("").as_bytes())
                {
                    // `mock` itself stays: with any other value the page would use the real API.
                    if name != "mock" {
                        query.insert(name.into_owned(), value.into_owned());
                    }
                }
            }
            if let Some(screen) = cli.screen.as_ref().filter(|s| !s.is_empty()) {
                query.insert("screen".to_string(), screen.clone());
            }
            query
        },
        fixed_size: cli.screenshot.as_ref().map(|_| Size {
            width: 1920,
            height: 1080,
        }),
        on_focus_change: Some(cl!(events => Arc::new(move |focused: bool| {
            events.emit(PlayOutEvent::WindowFocus(WindowFocusPayload { focused }))
        }))),
        force_foreground: Some(cl!(overlay_suite => Arc::new(move |hwnd: String| {
            let overlay = overlay_suite.get();
            async move {
                Ok(match overlay {
                    Some(overlay) => overlay.force_foreground(&hwnd).await,
                    None => false,
                })
            }
            .boxed()
        }))),
    })?);
    main_window.set(window.clone());

    // The game page's Steam links shown inside PlayOut (web_viewer); a game starting closes it.
    let web_viewer = Arc::new(create_web_viewer(WebViewerDeps {
        window: cl!(window => Arc::new(move || window.get())),
        emit: cl!(events => Arc::new(move |state: WebViewerState| {
            events.emit(PlayOutEvent::WebViewerState(state))
        })),
        log: create_logger("web-viewer"),
        electron: None,
        now: None,
    }));
    let _ = events.on(
        PlayOutEventName::SessionStarted,
        cl!(web_viewer => move |_event: &PlayOutEvent| web_viewer.close()),
    );
    let _ = events.on(
        PlayOutEventName::SessionStarted,
        cl!(memory_log => move |_event: &PlayOutEvent| memory_log.note("game started")),
    );
    let _ = events.on(
        PlayOutEventName::SessionEnded,
        cl!(memory_log => move |_event: &PlayOutEvent| memory_log.note("game ended")),
    );

    // Settings > System > Minimize to tray (tray.rs). Never during a screenshot run, which must quit by itself.
    let close_to_tray = Arc::new(create_close_to_tray(CloseToTrayOptions {
        enabled: {
            let screenshot = cli.screenshot.is_some();
            cl!(settings => Box::new(move || !screenshot && settings.get().system.minimize_to_tray))
        },
        create_tray: cl!(host => Box::new(move |actions: TrayActions| {
            create_app_tray(&host, actions)
        })),
        quit: cl!(host => Box::new(move || host.quit())),
        log: Some(create_logger("tray")),
    }));
    let main_browser_window: Option<BrowserWindow> = window.get();
    if let Some(win) = &main_browser_window {
        close_to_tray.attach(Arc::new(win.clone()));
    }
    let _ = settings.on_change(cl!(close_to_tray => move |_next| close_to_tray.sync()));

    // Whether an Upgrade menu action runs for a game; set once the upgrades service exists (created further down).
    let upgrades_late: Late<Arc<UpgradesService>> = Late::new();
    // Compress games automatically (set further down): Play's refusal names a compress it started, and how to
    // stop it.
    let auto_compress_ref: Late<Arc<AutoCompressService>> = Late::new();
    let upgrade_blocked: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> = cl!(upgrades_late, auto_compress_ref => Arc::new(move |game_id: &str| {
        let busy = upgrades_late
            .get()
            .is_some_and(|upgrades| upgrades.busy_for(game_id).is_some());
        if !busy {
            return None;
        }
        if auto_compress_ref
            .get()
            .is_some_and(|auto| auto.compressing(game_id))
        {
            Some(t_main("mainApp.autoCompressRunning", None))
        } else {
            Some(upgrade_running_message(&main_translate()))
        }
    }));
    // PC Saves (pc_saves): set once its service exists (further down); a launch reaches it only later.
    let pc_saves_ref: Late<Arc<PcSavesService>> = Late::new();
    let launcher_log = create_logger("launcher");
    let launcher = Arc::new(create_launcher(LauncherDeps {
        settings: settings.clone(),
        emulation: emulation.clone(),
        library: library.clone(),
        events: (*events).clone(),
        window: window.clone(),
        log: launcher_log.clone(),
        // Ryujinx binds pads by device id: the entries PlayOut wrote follow the pads connected now.
        before_launch: Some(cl!(emulator_setup, launcher_log => Arc::new(
            move |emulator_id: &str, exe: &Path, rom: Option<&str>, context| {
                let emulator_setup = emulator_setup.clone();
                let emulator_id = emulator_id.to_string();
                let exe = exe.to_path_buf();
                let rom = rom.map(str::to_string);
                let log = launcher_log.clone();
                async move {
                    // The hook cannot fail: its error is logged here, as the launcher logged it, and never stops
                    // the launch.
                    if let Err(err) = emulator_setup
                        .before_launch(&emulator_id, &exe, rom.as_deref(), context)
                        .await
                    {
                        log.warn(&format!(
                            "before-launch step for {emulator_id} failed: {err}"
                        ));
                    }
                }
                .boxed()
            }
        ))),
        // An upgrade rewriting the game's files (the Upgrade menu): every start of it waits until it ends.
        launch_blocked: Some(
            cl!(upgrade_blocked => Arc::new(move |game: &Game| upgrade_blocked(&game.id))),
        ),
        // A game the user added: a newer copy of its saves in the Emulation folder comes back first (PC Saves).
        before_game_launch: Some(cl!(pc_saves_ref => Arc::new(move |game: &Game, context| {
            let pc_saves = pc_saves_ref.get();
            let game = game.clone();
            async move {
                match pc_saves {
                    Some(pc_saves) => pc_saves.before_play(&game, context).await,
                    None => None,
                }
            }
            .boxed()
        }))),
    }));
    launcher_ref.set(launcher.clone());
    // PCSX2 scans the PS2 games it does not list yet once nothing runs: after a game, and when the library gained
    // games.
    let _ = events.on(
        PlayOutEventName::SessionEnded,
        cl!(emulator_setup => move |_event: &PlayOutEvent| emulator_setup.prewarm_pcsx2()),
    );
    // A game played here is read again by its achievements scan (Steam, RetroAchievements, GOG, Epic): nothing
    // else reads it again.
    let _ = events.on(
        PlayOutEventName::SessionEnded,
        cl!(achievements => move |event: &PlayOutEvent| {
            if let PlayOutEvent::SessionEnded(ended) = event {
                achievements.played(&ended.game_id, &ended.ended_at);
            }
        }),
    );

    // The home button and the in-game overlay (docs/home-overlay.md): the controller reader, the overlay window,
    // power profiles, display and media. Started with the deferred start-up work below.
    // The in-game overlay's helper and DLL ship beside the app (resources\ingame); missing = window overlay.
    let ingame_dir = host.resources_dir().join("ingame");
    let peer_party_late: Late<Arc<PeerPartyService>> = Late::new();
    let overlay = Arc::new(create_overlay_suite(OverlaySuiteDeps {
        settings: settings.clone(),
        // Close game on a PeerParty split-screen session closes PeerParty's window first, so every copy can save.
        stop_game: Some(
            cl!(peer_party_late, launcher => Arc::new(move |game_id: &str| {
                let peer_party = peer_party_late.get()?;
                let launcher = launcher.clone();
                let game_id = game_id.to_string();
                Some(
                    async move {
                        match peer_party.stop(&game_id).await {
                            Some(stopped) => stopped,
                            // No split-screen session of the game (known only once awaited): the launcher's own stop.
                            None => launcher.stop(&game_id).await,
                        }
                    }
                    .boxed(),
                )
            })),
        ),
        // Settings › Controls › On-screen keyboard: Windows' touch keyboard (else osk.exe), over any game.
        show_keyboard: Some(Arc::new(|| detach(show_touch_keyboard()))),
        library: library.clone(),
        launcher: launcher.clone(),
        events: events.clone(),
        log: Arc::new(|name: &str| create_logger(name)),
        user_data: user_data.clone(),
        // PlayStation and Switch controllers are read through SDL2: PlayOut's own Ryujinx ships an x64 SDL2.dll.
        sdl_candidates: cl!(host, user_data => Arc::new(move || {
            let exe = host.path(PathName::Exe);
            vec![
                exe.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join("Emulators")
                    .join("Ryujinx"),
                user_data.join("Emulators").join("Ryujinx"),
            ]
        })),
        // NOT-PORTED: `preload` (the path of Electron's preload script). There is no preload bridge: the overlay's
        // page is PlayOut's own UI (`WindowContent::App`), which reaches the API directly.
        load_overlay: {
            let mock = cli.mock;
            Arc::new(
                move |win: &BrowserWindow, extra_query: Option<IndexMap<String, String>>| {
                    let win = win.clone();
                    async move {
                        let mut query: IndexMap<String, String> = IndexMap::new();
                        query.insert("overlay".to_string(), "1".to_string());
                        if let Some(extra) = extra_query {
                            query.extend(extra);
                        }
                        if mock {
                            query.insert("mock".to_string(), "1".to_string());
                        }
                        // PORT-NOTE: the original loaded the Vite dev server's URL in development
                        // (ELECTRON_RENDERER_URL) and index.html otherwise; both are the app's own UI here.
                        win.load(WindowContent::App { query }).await?;
                        Ok(())
                    }
                    .boxed()
                },
            )
        },
        ingame_dir: Some(ingame_dir.clone()),
        screen: host.clone(),
        main_window: OverlaySuiteDepsMainWindow {
            hwnd: cl!(window => Arc::new(move || window.get().and_then(|w| w.native_handle()))),
            show: cl!(window => Arc::new(move || {
                window.restore();
                window.focus();
            })),
            out_of_sight: Some(
                cl!(window => Arc::new(move || window.is_minimized() || !window.is_visible())),
            ),
        },
        set_power_mode: cl!(system => Arc::new(move |mode: PowerMode| {
            let system = system.clone();
            async move { system.set_power_mode(mode).await }.boxed()
        })),
        system: system.clone(),
        // RivaTuner is told not to hook PlayOut's own windows (the overlay); a development run was electron.exe.
        self_exe: if host.is_packaged() {
            host.path(PathName::Exe)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        } else {
            None
        },
        // The overlay never pauses a game while an anti-cheat service runs (the same check as Enhanced Sleep/Wake
        // below).
        running_images: running_images_dep(),
        intel: None,
    }));
    overlay_suite.set(overlay.clone());

    // Enhanced Sleep/Wake (Settings > System, docs/sleep-wake.md).
    let sleep_wake = Arc::new(create_sleep_wake_service(SleepWakeDeps {
        log: create_logger("sleep"),
        user_data: user_data.clone(),
        enabled: cl!(settings => Arc::new(move || settings.get().system.enhanced_sleep_wake)),
        game_running: cl!(launcher => Arc::new(move || launcher.running().is_some())),
        native: overlay.native(),
        is_play_out_window: cl!(overlay => Arc::new(move |hwnd: &str| overlay.is_play_out_window(hwnd))),
        running_images: running_images_dep(),
        idle_state: cl!(host => Arc::new(move || host.system_idle_state(60).as_str().to_string())),
        run_elevated_script: run_elevated_script_dep(),
        own_pid: None,
        set_timer: None,
    }));
    if caps.sleep_wake {
        sleep_wake.start();
    }
    let _ = settings.on_change(cl!(sleep_wake => move |_next| sleep_wake.sync()));
    // Wake with the Xbox button (Settings > System; controller_wake). Off by default.
    let controller_wake = Arc::new(create_controller_wake_service(ControllerWakeDeps {
        log: create_logger("controller-wake"),
        user_data: user_data.clone(),
        enabled: cl!(settings => Box::new(move || settings.get().system.controller_wake)),
        probe: Box::new(|| async { Ok(read_wake_devices().await) }.boxed()),
        run_elevated_script: Box::new(|script: String| {
            async move { Ok(run_elevated_script(&script).await) }.boxed()
        }),
        events: events.clone(),
    }));
    if caps.sleep_wake {
        controller_wake.start();
    }
    let _ = settings.on_change(cl!(controller_wake => move |_next| controller_wake.sync()));
    // Both windows follow settings changes made in the other one (the overlay's music volume, Settings ›
    // Controls), at most once per 100 ms so a slider drag does not flood them.
    {
        let settings_changed_timer: Arc<Mutex<Option<AbortHandle>>> = Arc::new(Mutex::new(None));
        let _ = settings.on_change(cl!(settings, events => move |_next| {
            let mut timer = settings_changed_timer.lock();
            if let Some(pending) = timer.take() {
                pending.abort();
            }
            *timer = Some(set_timeout(
                100,
                cl!(settings, events, settings_changed_timer => move || {
                    *settings_changed_timer.lock() = None;
                    events.emit(PlayOutEvent::SettingsChanged(settings.get()));
                }),
            ));
        }));
    }
    register_music_protocol(
        &*host,
        MusicProtocolDeps {
            folder: cl!(settings => Arc::new(move || settings.get().music.folder.clone())),
            log: create_logger("music"),
        },
    );

    // PeerParty (LAN play, peerparty): downloaded into userData\PeerParty the first time a game is started with it.
    let peer_party = Arc::new(create_peer_party_service(PeerPartyServiceDeps {
        library: library.clone(),
        launcher: launcher.clone(),
        events: (*events).clone(),
        log: create_logger("peerparty"),
        user_data: user_data.clone(),
        processes: cl!(launcher => Arc::new(move || {
            let launcher = launcher.clone();
            async move { launcher.processes().await }.boxed()
        })),
        launch_blocked: Some(
            cl!(upgrade_blocked => Arc::new(move |game: &Game| upgrade_blocked(&game.id))),
        ),
        open_external: open_external_dep(&host),
        // Offline Mode (Settings > Library, per PC): Play starts PC games through code-reviewer-x/PeerParty's
        // build.
        offline_mode: Some({
            let offered = caps.offline_mode;
            cl!(settings => Arc::new(move || offered && settings.get().library.offline_mode))
        }),
        // PC Saves come back first, as before a normal start.
        before_game_launch: Some(cl!(pc_saves_ref => Arc::new(move |game: &Game, context| {
            let pc_saves = pc_saves_ref.get();
            let game = game.clone();
            async move {
                match pc_saves {
                    Some(pc_saves) => pc_saves.before_play(&game, context).await,
                    None => None,
                }
            }
            .boxed()
        }))),
        fetch: None,
        io: None,
        spawn: None,
        sleep: None,
        probe: None,
        probe_anti_cheat: None,
        platform: None,
        close_gently: None,
        signal: None,
    }));
    peer_party_late.set(peer_party.clone());
    // Turning Offline Mode on downloads its PeerParty in the background (or looks for a newer nightly build);
    // turning it off keeps the files.
    {
        let offline_mode_on = Arc::new(AtomicBool::new(settings.get().library.offline_mode));
        let (offered, mock) = (caps.offline_mode, cli.mock);
        let _ = settings.on_change(cl!(peer_party, log => move |next| {
            let on = next.library.offline_mode;
            let was = offline_mode_on.swap(on, Ordering::SeqCst);
            if on && !was && offered && !mock {
                detach(cl!(peer_party, log => async move {
                    if let Err(err) = peer_party
                        .refresh_offline(Some(RefreshOfflineOptions { force: Some(true) }))
                        .await
                    {
                        log.warn(&format!("PeerParty Offline: {err}"));
                    }
                }));
            }
        }));
    }
    // The overlay's PeerParty tab (docs/home-overlay.md, "PeerParty"): read only while the tab is open; the LAN
    // invite goes through PlayOutIngame64.exe's peerparty-invite.
    let peer_party_overlay = Arc::new(create_peer_party_overlay(PeerPartyOverlayDeps {
        log: create_logger("peerparty"),
        session: cl!(peer_party => Arc::new(move || peer_party.session())),
        overlay_state: cl!(overlay => Arc::new(move || {
            let state = overlay.overlay_state();
            PeerPartyOverlayTarget {
                game_id: state.game_id,
                program: state.program,
            }
        })),
        data_dir: user_data.join(PEERPARTY_FOLDER).join(DATA_DIR_NAME),
        helper: Arc::new(create_ingame_helper(IngameHelperDeps {
            log: create_logger("peerparty"),
            dir: ingame_dir.clone(),
            run: None,
            exists: None,
        })),
        // `whileGameRuns(work)`: the overlay suite runs the work while the game it opened over is not paused.
        while_game_runs: cl!(overlay => Arc::new(move |work: InviteWork| {
            let overlay = overlay.clone();
            async move { Ok(overlay.while_game_runs(move || work).await) }.boxed()
        })),
        io: None,
        now: None,
    }));

    // Recompilations (ARCHITECTURE.md §4.14): the catalogs load ~20 s after start and then daily; the start-up
    // update check of installed recompilations runs right after, then the ones set to update automatically are
    // updated.
    // Xbox / Xbox 360 conversions (Convert, Trim Games): PlayOut's own helper, beside the app (resources\xbox).
    // Streaming also reads CHD games' serials with it (their texture packs go with a download), and recompilation
    // setup programs that take the game unpacked get the player's disc image unpacked with it.
    let xbox_helper = host.resources_dir().join("xbox").join(HELPER_EXE);
    let local_delete_late: Late<Arc<LocalDeleteService>> = Late::new();
    let recomp = Arc::new(create_recomp_service(RecompServiceDeps {
        user_data: user_data.clone(),
        xbox_helper: Some(xbox_helper.clone()),
        exe_dir: resolve_paths().exe_dir,
        library: library.clone(),
        launcher: launcher.clone(),
        events: events.clone(),
        documents: Some(documents.clone()),
        // Save copies go to <Emulation folder>/Recompilations Saves (it follows Settings › Library's Emulation
        // folder).
        emulation_dir: Some(cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        }))),
        // The start-up catalog check (new recompilations) waits until the PC is online.
        is_online: Some(cl!(host => Arc::new(move || host.is_online()))),
        // The browser's Add: PlayOut's list of recompilations, and sending the ones added here (published by the
        // owner, suggested by anyone else); Remove moves an installed one to the Recycle Bin; Paste reads the
        // clipboard.
        cloud: Some(metadata_cloud_service.clone()),
        trash: Some(trash_dep(&host)),
        clipboard_text: Some(cl!(host => Arc::new(move || {
            let host = host.clone();
            async move { host.clipboard_read_text() }.boxed()
        }))),
        // An installed recompilation whose game is not in the library becomes a game of its own (and leaves with
        // it).
        recomp_games: Some(Arc::new(RecompGamesImpl {
            library: library.clone(),
            emulation: emulation.clone(),
            metadata: metadata.clone(),
            image_cache: image_cache.clone(),
            settings: settings.clone(),
        })),
        dialog: Arc::new(RecompDialogsImpl {
            window: window.clone(),
        }),
        // Import refuses a folder a running program was started from (the process monitor's list). No list: the
        // import does not move anything (whether a program runs from the folder is unknown).
        processes: Some(cl!(launcher => Arc::new(move || {
            let launcher = launcher.clone();
            // A launcher without the list fails with "the process list is not available" by itself.
            async move { launcher.processes().await }.boxed()
        }))),
        open_path: open_path_dep(&host),
        // A recompilation's play session ended: its achievements (recomp/achievements) are read again.
        after_played: Some(cl!(achievements => Arc::new(move |recomp_id: &str| {
            let achievements = achievements.clone();
            let recomp_id = recomp_id.to_string();
            detach(async move {
                let _ = achievements.recomp_played(&recomp_id).await;
            });
        }))),
        // "Delete the original disc image?": the file work and its guards are Delete from this PC's (set up below).
        original_image: Some(Arc::new(OriginalImageFilesImpl {
            local_delete: local_delete_late.clone(),
        })),
        log: create_logger("recomp"),
        root: None,
        fetch: None,
        load_catalog: None,
        fetch_releases: None,
        fetch_readme: None,
        install: None,
        uninstall: None,
        run: None,
        spawn: None,
        known_folders: None,
        machine: None,
        machine_id: None,
        now: None,
        start_delay_ms: None,
        refresh_every_ms: None,
        online_retry_ms: None,
        session_poll_ms: None,
        match_debounce_ms: None,
        image_test_ms: None,
        image_test_poll_ms: None,
        homedir: None,
        extract_xbox_image: None,
        unpacked_game_setups: None,
    }));
    recomp_late.set(recomp.clone());
    if caps.recomp {
        recomp.start();
    }
    // A recompilation's own card (the browser's Add to library) favourited or not in the library: the browser
    // follows.
    let _ =
        library.on_user_favorite(cl!(recomp => move |id: &str| recomp.note_library_favorite(id)));

    // VR mods (Settings › VR): the bundled VR mod list; downloads go to the "VR Mods" folder beside Recompilations.
    let vr_mods = Arc::new(create_vr_mods_service(VrModsServiceDeps {
        user_data: user_data.clone(),
        root: cl!(recomp => Arc::new(move || {
            let recomp = recomp.clone();
            async move {
                let install_root: PathBuf = recomp.install_root().await;
                install_root
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(VR_MODS_FOLDER)
            }
            .boxed()
        })),
        catalog_file: host.resources_dir().join("vr").join("vr-mods.json"),
        events: events.clone(),
        open_path: open_path_dep(&host),
        log: create_logger("vr-mods"),
        fetch: None,
        fetch_releases: None,
        fetch_readme: None,
        install: None,
        remove: None,
        run: None,
        now: None,
    }));

    // PS3 game updates (Sony's update list, installed through RPCS3 into Updates and DLC\PS3\dev_hdd0).
    let ps3_updates = Arc::new(create_ps3_update_service(Ps3UpdateServiceDeps {
        library: library.clone(),
        roms_root: cl!(settings => Arc::new(move || {
            settings.get().library.roms_root.clone().map(PathBuf::from)
        })),
        emulation_dir: cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        })),
        rpcs3_exe: cl!(emulation, emulator_setup => Arc::new(move || {
            let (emulation, emulator_setup) = (emulation.clone(), emulator_setup.clone());
            async move {
                emulation
                    .emulators()
                    .await
                    .into_iter()
                    .find(|e| e.id == "RPCS3")
                    .and_then(|e| e.path.map(PathBuf::from))
                    .or_else(|| emulator_setup.managed_exe("RPCS3"))
            }
            .boxed()
        })),
        rpcs3_running: Arc::new(|| {
            async {
                // Unknown: treated as running, so nothing is installed under it.
                running_image_names()
                    .await
                    .is_none_or(|images| images.contains("rpcs3.exe"))
            }
            .boxed()
        }),
        auto_update: cl!(settings => Arc::new(move || settings.get().emulators.ps3_auto_update)),
        // No downloads or installs while a game PlayOut started is being played.
        game_running: Some(cl!(launcher => Arc::new(move || launcher.running().is_some()))),
        is_online: Some(cl!(host => Arc::new(move || host.is_online()))),
        cache_dir: user_data.join("cache").join("ps3-updates"),
        events: events.clone(),
        run: Arc::new(run_process),
        log: create_logger("ps3-updates"),
        get: None,
        fetch: None,
        now: None,
        start_delay_ms: None,
        every_ms: None,
        kick_debounce_ms: None,
    }));
    if !cli.mock && caps.platform == HostPlatform::Windows {
        ps3_updates.start();
    }

    // The install queue (ARCHITECTURE.md §4.8): one download at a time, store installs and ROM downloads from
    // another PC alike. Both register their runner when created; it starts moving after the start-up scan (begin,
    // below).
    let install_queue = Arc::new(create_install_queue(InstallQueueDeps {
        state_file: user_data.join("installs").join("queue.json"),
        events: (*events).clone(),
        log: create_logger("install-queue"),
        now: None,
        settle_wait_ms: None,
    }));

    // Streaming (ARCHITECTURE.md §4.13): this PC as host (Sunshine, port forwarding, pairing) and as client
    // (paired hosts' games, Moonlight, ROM downloads). Started with the deferred start-up work below.
    // Set once the favourites list's service exists (further down); the streaming service only calls it later.
    let favorites_backup_ref: Late<Arc<FavoritesBackup>> = Late::new();
    let exe_text = text(&host.exe_path());
    // CHD images are read through the Xbox helper's `read`: a game's serial, for its texture packs and a PS3 game's
    // updates and DLC.
    let read_chd: ChdReader = cl!(xbox_helper => Arc::new(move |path: PathBuf, offset: u64, length: u64| {
        let xbox_helper = xbox_helper.clone();
        async move {
            Ok(chd_read(&xbox_helper, &path, offset, length, None, None)
                .await
                .map(ChdSlice::from))
        }
        .boxed()
    }));
    set_ps3_chd_reader(read_chd.clone());
    let streaming = Arc::new(create_streaming_service(StreamingServiceDeps {
        settings: settings.clone(),
        library: library.clone(),
        recomp_for: Some(cl!(recomp => Arc::new(move |game: &Game| recomp.recomp_for_game(game)))),
        // A client's stream of a card kept for its recompilation (its disc image is in the Recycle Bin) starts the
        // recompilation.
        launch_kept: Some(cl!(recomp => Arc::new(move |game: &Game| {
            let recomp = recomp.clone();
            let game_id = game.id.clone();
            let recomp_id = game.rom_removed.as_ref().map(|r| r.recomp_id.clone());
            async move {
                let started = recomp.launch_recomp(&game_id, recomp_id.as_deref()).await;
                match started {
                    RecompLaunchResult::Ok { .. } => LaunchKeptResult::Ok,
                    RecompLaunchResult::Failed { message, .. } => {
                        LaunchKeptResult::Failed { message }
                    }
                    RecompLaunchResult::NeedsFiles { .. } => LaunchKeptResult::Failed {
                        message: t_main("mainApp.recomp.needsFiles", None),
                    },
                    RecompLaunchResult::ChooseExe { .. } => LaunchKeptResult::Failed {
                        message: t_main("mainApp.recomp.chooseExe", None),
                    },
                    RecompLaunchResult::SaveConflict { .. } => LaunchKeptResult::Failed {
                        message: t_main("mainApp.recomp.saveConflict", None),
                    },
                }
            }
            .boxed()
        }))),
        first_start: Some(first_start),
        // A paired host's metadata and RetroAchievements logins fill the ones this PC has none of
        // (streaming/host_logins.rs).
        fill_logins: Some(
            cl!(settings => Arc::new(move |patch: ScrapersSettingsPatch| {
                settings.update(&SettingsPatch {
                    scrapers: Some(patch),
                    ..Default::default()
                });
            })),
        ),
        // The IGDB login, kept the same both ways (streaming/igdb_login_sync.rs). A pair taken from another PC goes
        // through Settings like the user's edit: its refusal memory is lifted and the review scores without one are
        // read.
        igdb_login: Some(StreamingServiceDepsIgdbLogin {
            status: Arc::new(|client_id: &str, client_secret: &str| {
                IGDB_LOGIN.status(client_id, client_secret)
            }),
            verify: cl!(settings => Arc::new(move || {
                let settings = settings.clone();
                async move {
                    IGDB_SCRAPER.token(&settings.get()).await?;
                    Ok(())
                }
                .boxed()
            })),
            adopt: cl!(settings => Arc::new(move |login: IgdbCredentials| {
                settings.update(&SettingsPatch {
                    scrapers: Some(ScrapersSettingsPatch {
                        igdb: Some(login),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            })),
        }),
        // The paired PCs' IGDB review scores fill the games that have none here
        // (streaming/review_scores_sync.rs).
        fill_review_scores: Some(cl!(library, events => Arc::new(move |fills| {
            let game_ids: Vec<String> = fill_synced_igdb_scores(&library, fills, now_ms());
            if !game_ids.is_empty() {
                events.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                    reason: LibraryChangedReason::Metadata,
                    game_ids: Some(game_ids.clone()),
                    moved_to: None,
                }));
            }
            game_ids
        }))),
        // The Library tabs, kept the same on the paired PCs (streaming/library_tabs_sync.rs): the newest change
        // wins.
        library_tabs: Some(StreamingServiceDepsLibraryTabs {
            file: user_data.join("library-tabs-sync.json"),
            apply: cl!(settings => Arc::new(move |tabs: Vec<LibraryTabDef>| {
                settings.update(&SettingsPatch {
                    ui: Some(UiSettingsPatch {
                        library_tabs: Some(Some(tabs)),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            })),
            after_change_ms: None,
        }),
        // The play time, added up on the paired PCs (streaming/playtime_sync.rs): their sessions of shared games.
        playtime: Some(StreamingServiceDepsPlaytime {
            file: user_data.join("playtime-sync.json"),
            after_game_ms: None,
        }),
        // A paired client's host-only game shows this PC's achievements of it (streaming/host_achievements.rs).
        achievements: Some(achievements.clone()),
        // The Steam achievements scan's answers go both ways with the paired PCs, so each Steam game is asked of
        // Steam once for them all (streaming/steam_achievements_sync.rs); counts only between PCs reading the same
        // Steam account.
        steam_achievements: Some(StreamingServiceDepsSteamAchievements {
            identity: cl!(achievements => Arc::new(move || {
                let achievements = achievements.clone();
                async move { achievements.steam_identity().await }.boxed()
            })),
            reads: cl!(achievements => Arc::new(move |since: i64| {
                let achievements = achievements.clone();
                async move { achievements.steam_reads(since).await }.boxed()
            })),
            take: cl!(achievements => Arc::new(move |reads: Vec<SteamRead>, same_account: Option<String>| {
                let achievements = achievements.clone();
                async move {
                    achievements
                        .take_steam_reads(&reads, same_account.as_deref())
                        .await
                }
                .boxed()
            })),
        }),
        // A paired client matches this PC's ROMs with its own RetroAchievements account by their hashes, and the
        // hosts' ROMs show this PC's own RetroAchievements counts once its scan read them.
        ra_hash: Some(
            cl!(achievements => Arc::new(move |game: &Game| achievements.ra_hash_of(game))),
        ),
        remote_retro: Some(
            cl!(achievements => Arc::new(move |game_id: &str| achievements.remote_retro(game_id))),
        ),
        // A host's Steam game whose page asked Steam about its Workshop here (the host had no answer for it).
        remote_workshop: Some(
            cl!(steam_tags => Arc::new(move |game_id: &str| steam_tags.remote_workshop(game_id))),
        ),
        launcher: launcher.clone(),
        scan: scan.clone(),
        emulation_dir: Some(cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        }))),
        // Another PC's favourites list arrived (or went) with the Emulation folder sync: read again now, not at the
        // next scan.
        on_emulation_files_changed: Some(cl!(favorites_backup_ref => Arc::new(
            move |paths: Vec<String>| {
                if paths.iter().any(|p| is_favorites_file_path(p)) {
                    if let Some(backup) = favorites_backup_ref.get() {
                        backup.note_library_changed(true);
                    }
                }
            }
        ))),
        read_chd: Some(read_chd),
        // A game this PC shares with a host gets what it lacks from the host's copy: no internet lookup for it.
        import_from_host: Some(cl!(library, image_cache => Arc::new(
            move |game_id: &str, update: ImportFromHostUpdate| {
                let (library, image_cache) = (library.clone(), image_cache.clone());
                let game_id = game_id.to_string();
                async move {
                    let ImportFromHostUpdate { metadata, art } = update;
                    let mut media = GameMedia::default();
                    let mut shots: Vec<(i64, String)> = Vec::new();
                    for a in art {
                        // Looked at again right before each copy: the metadata pipeline (or the user) may have set
                        // it meanwhile, and its file must not be written over.
                        let Some(now) = library.get_game(&game_id) else {
                            return Ok(());
                        };
                        let custom = |kind: MediaKind| {
                            now.user
                                .custom_media
                                .as_ref()
                                .is_some_and(|m| m.get(&kind).is_some_and(|v| !v.is_empty()))
                        };
                        let set = |value: &Option<String>| value.as_ref().is_some_and(|v| !v.is_empty());
                        let taken = match a.kind {
                            HostArtKind::Screenshot => {
                                now.media.screenshots.as_ref().is_some_and(|s| !s.is_empty())
                            }
                            HostArtKind::Cover => set(&now.media.cover) || custom(MediaKind::Cover),
                            HostArtKind::Hero => set(&now.media.hero) || custom(MediaKind::Hero),
                            HostArtKind::Logo => set(&now.media.logo) || custom(MediaKind::Logo),
                            HostArtKind::Icon => set(&now.media.icon) || custom(MediaKind::Icon),
                        };
                        if taken {
                            continue;
                        }
                        let Some(url) = image_cache
                            .import_host_copy(&game_id, a.kind.into(), &a.file, a.index)
                            .await
                            .filter(|url| !url.is_empty())
                        else {
                            continue;
                        };
                        match a.kind {
                            HostArtKind::Screenshot => {
                                let index = a.index.unwrap_or(shots.len() as i64);
                                shots.push((index, url));
                            }
                            HostArtKind::Cover => media.cover = Some(url),
                            HostArtKind::Hero => media.hero = Some(url),
                            HostArtKind::Logo => media.logo = Some(url),
                            HostArtKind::Icon => media.icon = Some(url),
                        }
                    }
                    if !shots.is_empty() {
                        // A stable sort, as Array.prototype.sort is.
                        shots.sort_by_key(|(index, _)| *index);
                        media.screenshots = Some(shots.into_iter().map(|(_, url)| url).collect());
                    }
                    let Some(current) = library.get_game(&game_id) else {
                        return Ok(());
                    };
                    // The host's match ids only where this PC still has none (its own ids always win).
                    let sources: IndexMap<String, String> = metadata
                        .sources
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(key, _)| {
                            !current
                                .metadata
                                .sources
                                .as_ref()
                                .is_some_and(|own| own.get(key).is_some_and(|v| !v.is_empty()))
                        })
                        .collect();
                    let mut metadata = metadata;
                    metadata.sources = Some(sources);
                    library.apply_metadata(
                        &game_id,
                        MetadataUpdate {
                            metadata: Some(metadata),
                            media: Some(media),
                            ..Default::default()
                        },
                        Some(ApplyMetadataOptions {
                            overwrite: Some(false),
                            ..Default::default()
                        }),
                    )?;
                    Ok(())
                }
                .boxed()
            }
        ))),
        // Systems only the hosts have ROMs for: registered (as a ROM scan would), so Filters › Platform lists them.
        register_system_platforms: Some(cl!(library, emulation, events => Arc::new(
            move |system_ids: Vec<String>| {
                let known: HashSet<String> =
                    library.platforms().into_iter().map(|p| p.id).collect();
                let fresh: Vec<Platform> = emulation
                    .platforms_for_systems(&system_ids)
                    .into_iter()
                    .filter(|p| !known.contains(&p.id))
                    .collect();
                if fresh.is_empty() {
                    return;
                }
                library.register_platforms(fresh);
                events.emit(PlayOutEvent::LibraryChanged(LibraryChangedPayload {
                    reason: LibraryChangedReason::Scan,
                    game_ids: None,
                    moved_to: None,
                }));
            }
        ))),
        // Diagnostics and tests: never ask the router to forward ports (hosting then works as "same network only").
        io: if std::env::var("PLAYOUT_STREAMING_NO_UPNP").as_deref() == Ok("1") {
            Some(PartialStreamingIo {
                upnp: Some(Arc::new(NoUpnp)),
                ..Default::default()
            })
        } else {
            None
        },
        events: (*events).clone(),
        log: create_logger("streaming"),
        data_dir: user_data.join("streaming"),
        install_queue: install_queue.clone(),
        firewall: if cfg!(windows) {
            Some(Arc::new(create_host_firewall(HostFirewallDeps {
                exe: host.exe_path(),
                state_file: user_data.join("streaming").join("firewall.json"),
                log: create_logger("firewall"),
                run_script: Arc::new(|script: &str| {
                    let script = script.to_string();
                    async move {
                        run_process(
                            "powershell.exe",
                            &compressed_power_shell_args(&script),
                            Some(RunOptions {
                                timeout_ms: Some(60_000),
                                ..Default::default()
                            }),
                        )
                        .await
                    }
                    .boxed()
                }),
                run_elevated_script: run_elevated_script_dep(),
            })))
        } else {
            None
        },
        app_version: host.version(),
        // The running exe, also for the portable build (its unpacked copy): Sunshine only runs while this PlayOut
        // does, and apps.json is written again at every host start. The portable stub would unpack the whole app
        // per stream and, killed with the stream, leave that copy in %TEMP%. startPlayOut (a fresh PlayOut) still
        // uses the stub. A custom --user-data-dir goes along, so the launch process reads this PlayOut's token
        // file.
        // PORT-NOTE: the original's development build was `"electron.exe" "<app folder>" --stream-launch`; a Rust
        // development build is its own exe, so both builds give the same command.
        app_command: format!("\"{exe_text}\" {STREAM_LAUNCH_FLAG}")
            + &(if has_user_data_dir_switch(&argv) {
                format!(" \"--user-data-dir={}\"", text(&host.user_data_dir()))
            } else {
                String::new()
            }),
        pipe_name: stream_launch_pipe_name(None),
        launch_token_file: user_data.join("streaming").join("stream-launch.token"),
        window: window.clone(),
        screen_size: cl!(host => Arc::new(move || {
            let display = host.primary_display();
            let size = display.size();
            Some(ScreenSize {
                width: (f64::from(size.width) * display.scale_factor).round() as _,
                height: (f64::from(size.height) * display.scale_factor).round() as _,
            })
        })),
        media_file: cl!(image_cache => Arc::new(move |media_url: &str| {
            // `new URL(url).pathname`; an address that does not parse resolves to nothing.
            let parsed = url::Url::parse(media_url).ok()?;
            image_cache.resolve(parsed.path())
        })),
        host_name: None,
        favorites_after_change_ms: None,
        game_id_timeout_ms: None,
        older_download_wait_ms: None,
    }));
    streaming_late.set(streaming.clone());
    remote_media.set(cl!(streaming => Arc::new(
        move |host_id: String, host_game_id: String, kind: String, rev: Option<String>| {
            let streaming = streaming.clone();
            async move {
                Ok(streaming
                    .remote_media(&host_id, &host_game_id, &kind, rev.as_deref())
                    .await)
            }
            .boxed()
        }
    ) as RemoteMediaResolver));
    // The paired hosts' ROMs are matched with this PC's own RetroAchievements account (its counts show on their
    // pages).
    achievements.use_remote(Arc::new(RemoteGames {
        streaming: streaming.clone(),
    }));
    // A host-only Steam game's page asks Steam about its Workshop like a local game's does (steam_tags
    // check_workshop).
    steam_tags.use_remote(Arc::new(RemoteGames {
        streaming: streaming.clone(),
    }));
    // Host-only ROMs that are new to this PC (a host's offer arrived) reach the RetroAchievements scan.
    let _ = events.on(
        PlayOutEventName::StreamingLibrary,
        cl!(achievements => move |_event: &PlayOutEvent| achievements.kick_retro(None)),
    );

    // Store accounts and the install tracker (ARCHITECTURE.md 4.8): after the scan service and the main window.
    // The accounts service asks the install service (created right after it) which games it is tracking.
    let installs_late: Late<Arc<InstallService>> = Late::new();
    // Steam's hidden games are matched against the library, so the sync follows anything that can add games.
    let sync_steam_hidden: Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync> = cl!(library, log => Arc::new(move || {
        let (library, log) = (library.clone(), log.clone());
        async move {
            match read_steam_hidden_apps(None).await {
                Ok(Some(hidden)) => {
                    let ids: HashSet<String> = hidden.iter().map(|id| id.to_string()).collect();
                    let changed = library.sync_store_hidden(SourceId::Steam, &ids);
                    if changed > 0 {
                        log.info(&format!("steam: {changed} game(s) changed hidden state"));
                    }
                }
                Ok(None) => {}
                Err(err) => log.warn(&format!("steam: hidden games sync failed: {err:#}")),
            }
        }
        .boxed()
    }));
    // GOG: hidden in Galaxy or in the gog.com library (flagged by the account import). When Galaxy's answer is
    // unknown, gog_hidden_ids keeps every store-hidden game hidden and applies the gog.com flags only.
    let sync_gog_hidden: Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync> = cl!(library, log => Arc::new(move || {
        let (library, log) = (library.clone(), log.clone());
        async move {
            match read_galaxy_hidden_gog_ids(GalaxyHiddenOptions::default()).await {
                Ok(galaxy) => {
                    let changed = library.sync_store_hidden(
                        SourceId::Gog,
                        &gog_hidden_ids(galaxy.as_ref(), &library.games()),
                    );
                    if changed > 0 {
                        log.info(&format!("gog: {changed} game(s) changed hidden state"));
                    }
                }
                Err(err) => log.warn(&format!("gog: hidden games sync failed: {err:#}")),
            }
        }
        .boxed()
    }));
    let accounts = Arc::new(
        create_accounts_service(AccountsDeps {
            settings: settings.clone(),
            library: library.clone(),
            events: events.clone(),
            metadata: metadata.clone(),
            window: window.clone(),
            user_data: user_data.clone(),
            resources_dir: resources_dir.clone(),
            log: create_logger("accounts"),
            // logs/store-import.log: each HTTP attempt of an owned-library import (no keys or tokens) and its
            // outcome.
            import_trace: Some(Arc::new(create_diag_log(
                &user_data.join("logs").join("store-import.log"),
            ))),
            tracked_installs: Some(cl!(installs_late => Arc::new(move || {
                installs_late
                    .get()
                    .map(|installs| installs.tracked_game_ids())
                    .unwrap_or_default()
            }))),
            on_signed_out: Some(cl!(achievements => Arc::new(move |source: StoreSourceId| {
                match source {
                    StoreSourceId::Steam => achievements.steam_signed_out(),
                    StoreSourceId::Gog => achievements.store_signed_out("gog"),
                    StoreSourceId::Epic => achievements.store_signed_out("epic"),
                    _ => {}
                }
            }))),
            on_owned_imported: Some(cl!(
                install_sizes, achievements, sync_steam_hidden, sync_gog_hidden => Arc::new(
                    move |source: StoreSourceId| {
                        // Signing in to Steam imports the owned list, so this also fills achievements right after
                        // a sign-in. New owned games that are not installed: their sizes, for the Library's size
                        // sort and filter.
                        detach(cl!(install_sizes => async move {
                            let _ = install_sizes.fill_store_sizes().await;
                        }));
                        match source {
                            StoreSourceId::Steam => {
                                detach(sync_steam_hidden());
                                detach(cl!(achievements => async move {
                                    let _ = achievements.sync_steam().await;
                                }));
                            }
                            StoreSourceId::Gog => {
                                detach(sync_gog_hidden());
                                // Signing in to GOG imports the owned list: GOG's achievements of its games are
                                // read then.
                                detach(cl!(achievements => async move {
                                    achievements.sync_store("gog").await;
                                }));
                            }
                            // Signing in to Epic imports the owned list too: Epic's achievements of its games are
                            // read then.
                            StoreSourceId::Epic => {
                                detach(cl!(achievements => async move {
                                    achievements.sync_store("epic").await;
                                }));
                            }
                            _ => {}
                        }
                    }
                )
            )),
            token_store: None,
            auth_windows: None,
            accounts: None,
            clear_partition: None,
        })
        .await?,
    );
    let installs = Arc::new(create_install_service(InstallDeps {
        library: library.clone(),
        accounts: accounts.clone(),
        scan: scan.clone(),
        events: events.clone(),
        log: create_logger("installs"),
        queue: install_queue.clone(),
        io: None,
        probe_for: None,
        timing: None,
    }));
    installs_late.set(installs.clone());
    // Steam DLC: the install-time picker and Manage DLC (steam_dlc). A choice made before the install is applied
    // once the game is installed (Steam closed and opened again).
    let steam_dlc = Arc::new(create_steam_dlc_service(SteamDlcDeps {
        library: library.clone(),
        events: events.clone(),
        log: create_logger("steam-dlc"),
        plans_file: user_data.join("steam-dlc-plans.json"),
        game_running: cl!(launcher => Arc::new(move || launcher.running().is_some())),
        open_external: open_external_dep(&host),
        owned_apps: Some(cl!(accounts => Arc::new(move || {
            let accounts = accounts.clone();
            async move { accounts.steam_owned_apps().await }.boxed()
        }))),
        install_active: Some(cl!(installs => Arc::new(move || installs.tracked_game_ids()))),
        io: None,
        steam_paths: None,
        app_dlc: None,
        names: None,
        now: None,
        shutdown_timeout_ms: None,
        poll_ms: None,
        retry_ms: None,
        change_delay_ms: None,
        start_delay_ms: None,
    }));
    if caps.steam_dlc {
        steam_dlc.start();
    }
    // Upgrades (the game page's Upgrade menu, upgrades): tools and files go to the Upgrades folder beside
    // PlayOut.exe (kept by the installer), per-game facts to userData\upgrades.json. PowerShell: a worker for the
    // quick checks (graphics card, drive, signatures) and a small pool for measuring game folders (minutes each).
    let upgrades_log = create_logger("upgrades");
    let upgrades_http = cl!(upgrades_log => move |signal: Option<CancellationToken>| HttpDeps {
        log: upgrades_log.clone(),
        signal,
        fetch: None,
        retry_delay_ms: None,
    });
    // The quick checks run when the Upgrade menu opens: the host closes after 2 minutes unused.
    let upgrades_ps = Arc::new(create_ps_worker(PsWorkerOptions {
        log: upgrades_log.clone(),
        idle_ms: Some(2 * 60_000),
        init: None,
        exe: None,
        keep_warm: None,
    }));
    // Folder measures each get a PowerShell of their own (up to three at once), so one huge game never makes
    // another game's measure wait behind it.
    let upgrades_measure_ps = Arc::new(create_ps_pool(PsPoolOptions {
        size: 3,
        create: cl!(upgrades_log => Arc::new(move || {
            create_ps_worker(PsWorkerOptions {
                log: upgrades_log.clone(),
                idle_ms: None,
                init: None,
                exe: None,
                keep_warm: None,
            })
        })),
        idle_ms: None,
    }));
    let upgrades = Arc::new(create_upgrades_service(UpgradesServiceDeps {
        library: library.clone(),
        is_game_running: cl!(launcher => Arc::new(move |game_id: &str| {
            launcher.running().is_some_and(|running| running.game_id == game_id)
        })),
        events: (*events).clone(),
        log: upgrades_log.clone(),
        paths: UpgradesServiceDepsPaths {
            upgrades_dir: upgrades_dir_beside(&resolve_paths().exe_dir),
            fallback_upgrades_dir: Some(user_data.join(UPGRADES_FOLDER)),
            facts_file: user_data.join("upgrades.json"),
        },
        http: UpgradesServiceDepsHttp {
            fetch_json: cl!(upgrades_http => Arc::new(move |url: &str| {
                let deps = upgrades_http(None);
                let url = url.to_string();
                async move { fetch_json::<Value>(&url, &deps, None).await }.boxed()
            })),
            fetch_text: cl!(upgrades_http => Arc::new(move |url: &str| {
                let deps = upgrades_http(None);
                let url = url.to_string();
                async move { fetch_text(&url, &deps).await }.boxed()
            })),
            download: cl!(upgrades_http => Arc::new(
                move |d: ResolvedDownload, dir: &Path, signal: Option<CancellationToken>| {
                    let deps = upgrades_http(signal);
                    let dir = dir.to_path_buf();
                    async move { download_file(&d, &dir, &deps, None).await }.boxed()
                }
            )),
        },
        powershell: upgrades_ps.clone(),
        measure_powershell: Some(upgrades_measure_ps.clone()),
        archive: UpgradesServiceDepsArchive {
            extract: cl!(upgrades_http, upgrades_log => Arc::new(
                move |file: &Path, dest_dir: &Path, tools_dir: &Path| {
                    let (file, dest_dir, tools_dir) = (
                        file.to_path_buf(),
                        dest_dir.to_path_buf(),
                        tools_dir.to_path_buf(),
                    );
                    let deps = upgrades_http(None);
                    let log = upgrades_log.clone();
                    async move {
                        extract_archive(
                            &file,
                            &dest_dir,
                            &ExtractArchiveDeps {
                                seven_zip: Arc::new(move || {
                                    let (tools_dir, deps) = (tools_dir.clone(), deps.clone());
                                    async move { ensure_seven_zip(&tools_dir, deps).await }.boxed()
                                }),
                                run: Arc::new(run_process),
                                log,
                                remove_timeout_ms: None,
                            },
                            Some(ExtractArchiveOptions::default()),
                        )
                        .await
                    }
                    .boxed()
                }
            )),
        },
        spawn_tool: Arc::new(spawn_tool),
        spawn_detached: Arc::new(spawn_detached),
        spawn_compact: Arc::new(spawn_compact),
        verify_signer: cl!(upgrades_ps => Arc::new(
            move |path: &Path, signer: &str, company: Option<&str>| {
                let ps = upgrades_ps.clone();
                let (path, signer, company) = (
                    path.to_path_buf(),
                    signer.to_string(),
                    company.map(str::to_string),
                );
                async move { verify_signer(&*ps, &path, &signer, company.as_deref()).await }.boxed()
            }
        )),
        is_process_running: Some(Arc::new(|image_name: &str| {
            let image_name = image_name.to_lowercase();
            async move {
                // Unknown: treated as running, so the app's library is left alone.
                running_image_names()
                    .await
                    .is_none_or(|images| images.contains(&image_name))
            }
            .boxed()
        })),
        sha256_file: None,
        free_space: None,
        now: None,
        modules: None,
        lookup_wait_ms: None,
        measure_wait_ms: None,
        scan_wait_ms: None,
    }));
    upgrades_late.set(upgrades.clone());
    // Epic games are sized from Epic's own build manifests while Epic is signed in.
    install_sizes.use_epic_account(cl!(accounts => Arc::new(move |refresh: Option<bool>| {
        let accounts = accounts.clone();
        async move { accounts.epic_access_token(refresh).await }.boxed()
    })));
    // Xbox 360 recompilations' own achievements: their unlock file and the game's own achievement table.
    achievements.use_recomp(Arc::new(create_recomp_achievements(
        RecompAchievementsDeps {
            dir: user_data.join("recomp-achievements"),
            source: cl!(recomp => Arc::new(move |id: &str| {
                let recomp = recomp.clone();
                let id = id.to_string();
                async move { recomp.achievement_source(&id).await }.boxed()
            })),
            log: create_logger("recomp-achievements"),
            language: None,
        },
    )));
    // GOG games' achievements are read with the GOG account signed in to PlayOut (achievements/gog.rs).
    achievements.use_gog_account(cl!(accounts => Arc::new(move || {
        let accounts = accounts.clone();
        async move {
            Ok(accounts
                .gog_credential()
                .await
                .map(|gog| GogAccountCredential {
                    user_id: gog.user_id,
                    refresh_token: gog.refresh_token,
                }))
        }
        .boxed()
    })));
    // Epic games' achievements are read with the Epic account signed in to PlayOut (achievements/epic.rs).
    // An Epic copy with a Steam app id keeps Steam's achievements while Epic is signed out.
    achievements.use_epic_account(
        cl!(accounts => Arc::new(move |refresh: bool| {
            let accounts = accounts.clone();
            async move {
                let epic = accounts.epic_credential(Some(refresh)).await?;
                Ok(epic.map(|epic| EpicAccountCredential {
                    account_id: epic.account_id,
                    access_token: epic.access_token,
                }))
            }
            .boxed()
        })),
        Some(cl!(accounts => Arc::new(move || accounts.epic_signed_in()))),
    );
    // A recompilation installed (or changed): its games' achievements are read now, not only once the page opens.
    let _ = events.on(
        PlayOutEventName::RecompChanged,
        cl!(achievements => move |event: &PlayOutEvent| {
            if let PlayOutEvent::RecompChanged(changed) = event {
                let ids = changed.ids.clone();
                detach(cl!(achievements => async move {
                    achievements.recomp_changed(Some(&ids)).await;
                }));
            }
        }),
    );
    achievements.use_steam_account(cl!(accounts => Arc::new(move |refresh: bool| {
        let accounts = accounts.clone();
        async move {
            let tokens = accounts.steam_credential(Some(refresh)).await;
            Ok(tokens.map(|tokens| match tokens {
                SteamTokens::Web(web) => SteamCredential::Token(SteamTokenCredential {
                    steam_id64: web.steam_id64,
                    access_token: web.webapi_token,
                }),
                SteamTokens::Apikey(key) => SteamCredential::Key(SteamKeyCredential {
                    steam_id64: key.steam_id64,
                    key: key.api_key,
                }),
            }))
        }
        .boxed()
    })));
    // The greyed cards follow the account: every user-initiated installed scan of a signed-in store re-imports its
    // owned list (the tracker's confirming scans run as `reason: 'confirm'` and never reach this listener).
    // A game installed (or reinstalled) while PlayOut runs is confirmed by a scan that never reaches
    // on_source_scanned: every scan that changed the library sizes whatever has no current size (the others are
    // skipped at no cost).
    let _ = events.on(
        PlayOutEventName::LibraryChanged,
        cl!(
            install_sizes, emulator_setup, achievements, ratings, local_players, steam_tags,
            steam_screenshots, recomp, ps3_updates => move |event: &PlayOutEvent| {
                let PlayOutEvent::LibraryChanged(change) = event else {
                    return;
                };
                let reason = change.reason;
                if reason == LibraryChangedReason::Scan {
                    detach(cl!(install_sizes => async move {
                        let _ = install_sizes.measure(None).await;
                    }));
                    emulator_setup.prewarm_pcsx2();
                }
                // New Steam games, Steam's imported last played times and play sessions (here, or synced from a
                // paired PC) reach the achievements scan once things settle.
                if matches!(
                    reason,
                    LibraryChangedReason::Scan
                        | LibraryChangedReason::Import
                        | LibraryChangedReason::Update
                        | LibraryChangedReason::Session
                ) {
                    achievements.kick();
                }
                if reason != LibraryChangedReason::Session && reason != LibraryChangedReason::Remove {
                    // A recompilation uninstalled (or Play switched away from it): its counts leave the card.
                    achievements.forget_stale_recomp();
                    ratings.kick();
                    local_players.kick();
                    steam_tags.kick();
                    steam_screenshots.kick();
                    recomp.kick();
                    ps3_updates.kick();
                }
            }
        ),
    );
    let _ = scan.on_source_scanned(cl!(
        install_sizes, library, achievements, accounts, log, sync_steam_hidden, sync_gog_hidden =>
        move |id: SourceId| {
            // A scan finds new installs and moved folders; only that source's games are measured again.
            let ids: Vec<String> = library
                .games()
                .into_iter()
                .filter(|g| g.source == id)
                .map(|g| g.id)
                .collect();
            detach(cl!(install_sizes => async move {
                let _ = install_sizes.measure(Some(ids)).await;
            }));
            // New ROMs are hashed (for paired clients) and matched with RetroAchievements; known ones are not
            // asked again.
            if id == SourceId::Rom {
                achievements.kick_retro(None);
            }
            if id == SourceId::Manual || id == SourceId::Rom {
                return;
            }
            if id == SourceId::Steam {
                detach(sync_steam_hidden());
            }
            if id == SourceId::Gog {
                detach(sync_gog_hidden());
            }
            detach(cl!(accounts, log => async move {
                if let Err(err) = accounts.import_owned(&[id]).await {
                    log.warn(&format!("{id}: owned import failed: {err:#}"));
                }
            }));
        }
    ));

    let updates = Arc::new(create_update_service(UpdateServiceDeps {
        events: (*events).clone(),
        log: create_logger("updates"),
        current_version: host.version(),
        packaged: host.is_packaged(),
        // The Linux packages do not replace themselves: like the portable exe, the new version is a download.
        portable: std::env::var_os("PORTABLE_EXECUTABLE_FILE").is_some_and(|v| !v.is_empty())
            || crate::util::paths::has_portable_marker(&host.exe_path())
            || !caps.self_update,
        updater: {
            let updater = Arc::new(AppUpdater::new(host.clone()));
            Arc::new(move || updater.clone())
        },
    }));

    let convert = Arc::new(create_convert_service(ConvertServiceDeps {
        tool_root: user_data.join("tools").join("game-format-converter"),
        work_dir: user_data.join("tools").join("convert-work"),
        emulation_dir: cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        })),
        emulator_path: cl!(emulation => Arc::new(move |id: &str| {
            let emulation = emulation.clone();
            let id = id.to_string();
            async move {
                emulation
                    .emulators()
                    .await
                    .into_iter()
                    .find(|e| e.id == id)
                    .and_then(|e| e.path.map(PathBuf::from))
            }
            .boxed()
        })),
        library: library.clone(),
        rom_extensions: cl!(emulation => Arc::new(move |system_id: &str| {
            let system = emulation.find_system(system_id)?;
            Some(
                system
                    .extensions
                    .iter()
                    .chain(system.dir_extensions.iter().flatten())
                    .map(|e| e.to_lowercase())
                    .collect::<Vec<String>>(),
            )
        })),
        image_cache: image_cache.clone(),
        trash: trash_dep(&host),
        rescan_roms: cl!(scan => Arc::new(move || {
            let scan = scan.clone();
            async move {
                scan.run(Some(vec![SourceId::Rom]), None).await?;
                Ok(())
            }
            .boxed()
        })),
        emit: cl!(events => Arc::new(move |status: ConvertStatus| {
            events.emit(PlayOutEvent::ConvertProgress(status))
        })),
        xbox_helper: Some(xbox_helper.clone()),
        // PS5 packages: PlayOut's PS5 package helper (PS5PKGTool's extraction), beside the app like the Xbox one.
        ps5_helper: Some(
            host.resources_dir()
                .join("ps5pkg")
                .join("PlayOutPs5Pkg.exe"),
        ),
        log: create_logger("convert"),
        run: None,
        ensure: None,
        unpack_ps4: None,
        run_helper: None,
    }));

    // Trim Games (Settings › Convert): new ROM games go through Convert's runs, one direction at a time.
    let auto_trim = Arc::new(create_auto_trim_service(AutoTrimDeps {
        enabled: cl!(settings => Arc::new(move || settings.get().library.trim_games)),
        library: library.clone(),
        convert: convert.clone(),
        wait_reason: cl!(launcher, install_queue, upgrades => Arc::new(move || {
            if launcher.running().is_some() {
                return Some(t_main("mainApp.trimWait.gameRunning", None));
            }
            if install_queue.list().iter().any(|e| {
                e.kind == InstallQueueEntryKind::HostRom && e.state == InstallQueueEntryState::Active
            }) {
                return Some(t_main("mainApp.trimWait.romDownloading", None));
            }
            // A compress (Compress games automatically, or the Upgrade menu) reads and writes a whole game folder.
            if upgrades.any_busy() {
                return Some(t_main("mainApp.trimWait.upgradeRunning", None));
            }
            None
        })),
        events: events.clone(),
        xbox_info: Some(helper_xbox_info(&xbox_helper, None, None)),
        state_file: Some(user_data.join("trim-games.json")),
        log: create_logger("trim"),
        settle_ms: None,
        poll_ms: None,
        now: None,
        sleep: None,
        in_use: None,
        max_batch: None,
    }));
    // What an Xbox helper run killed with PlayOut left (`*.playout-partial*` only) in the Xbox and Xbox 360 ROM
    // folders.
    detach(cl!(settings, emulation, log => async move {
        let swept: anyhow::Result<()> = async {
            let Some(roms_root) = settings
                .get()
                .library
                .roms_root
                .clone()
                .filter(|root| !root.is_empty())
                .map(PathBuf::from)
            else {
                return Ok(());
            };
            let mut folders: Vec<PathBuf> = Vec::new();
            // A ROM folder that cannot be listed has nothing to sweep.
            if let Ok(mut entries) = tokio::fs::read_dir(&roms_root).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
                    if !is_dir {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let system = emulation.find_system_for_folder(&name).map(|s| s.id);
                    if matches!(system.as_deref(), Some("xbox") | Some("xbox360")) {
                        folders.push(roms_root.join(&name));
                    }
                }
            }
            for path in sweep_partials(&folders, None).await {
                log.info(&format!(
                    "Removed an unfinished Xbox conversion: {}",
                    path.display()
                ));
            }
            Ok(())
        }
        .await;
        if let Err(err) = swept {
            log.warn(&format!("Unfinished Xbox conversions not removed: {err:#}"));
        }
    }));
    let _ = scan.on_new_games(cl!(auto_trim => move |id: SourceId, game_ids: &[String]| {
        if id == SourceId::Rom {
            auto_trim.add(game_ids);
        }
    }));
    // What every Convert run makes (the user's own runs too, such as an RVZ turned back into an ISO) is never
    // trimmed back.
    let _ = events.on(
        PlayOutEventName::ConvertProgress,
        cl!(auto_trim => move |event: &PlayOutEvent| {
            if let PlayOutEvent::ConvertProgress(status) = event {
                auto_trim.note_convert_status(status);
            }
        }),
    );
    // Switched on (not at start-up): the ROM games already in the library are looked at once.
    {
        let trim_on = Arc::new(AtomicBool::new(settings.get().library.trim_games));
        let _ = settings.on_change(cl!(auto_trim => move |next| {
            let on = next.library.trim_games;
            let was = trim_on.swap(on, Ordering::SeqCst);
            if on && !was {
                auto_trim.check_library();
            }
        }));
    }
    // A ROM downloaded from a paired PC keeps the host's file: that file name is how the two PCs know it is one
    // game.
    let _ = events.on(
        PlayOutEventName::StreamingDownload,
        cl!(auto_trim => move |event: &PlayOutEvent| {
            if let PlayOutEvent::StreamingDownload(p) = event {
                if p.state == RomDownloadProgressState::Done {
                    if let Some(installed) = p.installed_game_id.as_ref().filter(|id| !id.is_empty()) {
                        auto_trim.mark_host_download(installed);
                    }
                }
            }
        }),
    );

    // "Delete from this PC": ROM files / a manual game's folder to the Recycle Bin, or the store's own uninstall.
    let local_delete = Arc::new(create_local_delete_service(LocalDeleteDeps {
        library: library.clone(),
        image_cache: image_cache.clone(),
        roms_root: cl!(settings => Arc::new(move || {
            settings.get().library.roms_root.clone().map(PathBuf::from)
        })),
        // A PS3 / Switch / Xbox 360 game's updates and DLC in its Updates and DLC folder go with it (when asked).
        emulation_dir: Some(cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        }))),
        app_folders: cl!(host, settings, user_data => Arc::new(move || {
            let current = settings.get();
            let exe = host.path(PathName::Exe);
            let mut folders: Vec<PathBuf> = vec![
                exe.parent().map(Path::to_path_buf).unwrap_or_default(),
                user_data.clone(),
                current
                    .library
                    .roms_root
                    .clone()
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                emulation_dir_of(&current, &user_data),
            ];
            folders.retain(|folder| !folder.as_os_str().is_empty());
            folders
        })),
        keep_folders: cl!(settings, user_data => Arc::new(move || {
            let emu = emulation_dir_of(&settings.get(), &user_data);
            ["saves", "states", "storage", "bios"]
                .iter()
                .map(|d| emu.join(d))
                .collect::<Vec<PathBuf>>()
        })),
        running: cl!(launcher => Arc::new(move || launcher.running())),
        busy_ids: cl!(install_queue, installs => Arc::new(move || {
            install_queue
                .list()
                .into_iter()
                .map(|e| e.game_id)
                .chain(installs.tracked_game_ids())
                .collect::<Vec<String>>()
        })),
        convert_running: Some(cl!(convert => Arc::new(move || {
            let convert = convert.clone();
            async move { convert.status().await.running }.boxed()
        }))),
        upgrade_running: Some(
            cl!(upgrades => Arc::new(move |game_id: &str| upgrades.busy_for(game_id).is_some())),
        ),
        // A ROM a paired PC is downloading from this one is never moved meanwhile.
        files_being_sent: Some(cl!(streaming => Arc::new(move || streaming.files_being_sent()))),
        // A background fetch of the game's missing updates and DLC stops before its files go.
        stop_updates_fetch: Some(cl!(streaming => Arc::new(move |game_id: &str| {
            let streaming = streaming.clone();
            let game_id = game_id.to_string();
            async move {
                streaming.stop_updates_fetch(&game_id).await;
            }
            .boxed()
        }))),
        store_name: cl!(accounts => Arc::new(move |source: StoreSourceId| {
            accounts
                .account(source)
                .map(|account| account.store_name())
                // Every store has an account; one without would have failed the delete in the original.
                .unwrap_or_else(|_| source.to_string())
        })),
        client: cl!(scan => Arc::new(move |source: StoreSourceId| {
            let scan = scan.clone();
            async move { scan.client(source).await }.boxed()
        })),
        rescan: cl!(scan => Arc::new(move |source: SourceId| {
            let scan = scan.clone();
            async move {
                scan.run(Some(vec![source]), None).await?;
                Ok(())
            }
            .boxed()
        })),
        log: create_logger("local-delete"),
        protected_folders: None,
        forget_rom_set: None,
        io: None,
    }));
    local_delete_late.set(local_delete.clone());

    // Moving the Emulation folder (Settings › Library): never into PlayOut's install folder (this one, the folders
    // it ran from before, the pre-0.9.21 default) or its data folder. The installer records this exeDir as
    // InstallDir.
    let pc_saves_for_move = pc_saves_ref.clone();
    let emulation_move = Arc::new(create_emulation_move_service(EmulationMoveServiceDeps {
        settings: settings.clone(),
        user_data: user_data.clone(),
        documents: documents.clone(),
        forbidden: cl!(exe_dir_now, local_app_data, user_data, install_move => Arc::new(move || {
            let mut roots: Vec<ForbiddenRoot> = forbidden_roots(ForbiddenRootsInput {
                exe_dir: installed.then(|| exe_dir_now.clone()),
                install_dir: None,
                local_app_data: Some(local_app_data.clone()),
                user_data: user_data.clone(),
            });
            if installed {
                roots.extend(install_move.rebase_from.iter().map(|path| ForbiddenRoot {
                    path: PathBuf::from(path),
                    kind: ForbiddenRootKind::Install,
                }));
            }
            roots
        })),
        busy: cl!(launcher, emulator_setup, convert, streaming => Arc::new(move |from: &Path| {
            let (launcher, emulator_setup, convert, streaming) = (
                launcher.clone(),
                emulator_setup.clone(),
                convert.clone(),
                streaming.clone(),
            );
            let from = from.to_path_buf();
            async move {
                if launcher.running().is_some() {
                    return Some(t_main("mainEmulationMove.busy.game", None));
                }
                if emulator_setup.status().await.progress.total > 0 {
                    return Some(t_main("mainEmulationMove.busy.setup", None));
                }
                if convert.status().await.running {
                    return Some(t_main("mainEmulationMove.busy.convert", None));
                }
                if streaming
                    .files_being_sent()
                    .iter()
                    .any(|p| is_same_or_inside(&from, Path::new(p)))
                {
                    return Some(t_main("mainEmulationMove.busy.sending", None));
                }
                let emulators: Vec<String> = emulator_setup.running_emulators().await;
                if !emulators.is_empty() {
                    return Some(t_main(
                        "mainEmulationMove.busy.emulator",
                        Some(&translate_vars! { "names" => emulators.join(", ") }),
                    ));
                }
                None
            }
            .boxed()
        })),
        hold_sync: Some(cl!(streaming => Arc::new(move || streaming.hold_emulation_sync()))),
        // The saves' last-synced hashes moved with the copies (a folder chosen without moving forgets them).
        before_switch: Some(
            cl!(recomp, pc_saves_for_move => Arc::new(move |from: &Path, to: &Path| {
                let (recomp, pc_saves) = (recomp.clone(), pc_saves_for_move.get());
                let (from, to) = (from.to_path_buf(), to.to_path_buf());
                async move {
                    recomp.note_emulation_folder_moved(&from, &to).await?;
                    if let Some(pc_saves) = pc_saves {
                        pc_saves.note_emulation_folder_moved(&from, &to).await?;
                    }
                    Ok(())
                }
                .boxed()
            })),
        ),
        after_switch: Some(
            cl!(emulation, settings, log => Arc::new(move |from: &Path, to: &Path| {
                let (emulation, settings, log) = (emulation.clone(), settings.clone(), log.clone());
                let (from, to) = (from.to_path_buf(), to.to_path_buf());
                async move {
                    // Folders the new place lacks (a folder used as it is); the emulators are pointed at it by the
                    // emulator setup's own settings watcher (configs, junctions, BIOS links), the ROM folder by
                    // keep_roms_root_in_sync.
                    let system_ids: Vec<String> =
                        emulation.systems().into_iter().map(|system| system.id).collect();
                    if let Err(err) =
                        generate_folders_at(GeneratedFolderKind::Emulation, &to, &system_ids).await
                    {
                        log.warn(&format!("Emulation folders could not be completed: {err:#}"));
                    }
                    // Other paths saved inside the old folder follow, when the moved one exists.
                    let s = settings.get();
                    let moved = |path: Option<&str>| -> Option<String> {
                        let path = path.filter(|p| !p.is_empty())?;
                        let next = rebase_path(Path::new(path), &from, &to)?;
                        next.exists().then(|| text(&next))
                    };
                    let mut overrides: IndexMap<String, String> = IndexMap::new();
                    let mut overrides_changed = false;
                    for (id, path) in s.emulators.overrides.iter() {
                        let next = moved(Some(path.as_str()));
                        overrides_changed |= next.is_some();
                        overrides.insert(id.clone(), next.unwrap_or_else(|| path.clone()));
                    }
                    let esde_home = moved(s.library.esde_home.as_deref());
                    let cores_dir = moved(s.emulators.cores_dir.as_deref());
                    let music = moved(s.music.folder.as_deref());
                    if esde_home.is_some() || cores_dir.is_some() || music.is_some() || overrides_changed {
                        settings.update(&SettingsPatch {
                            library: esde_home.map(|esde_home| LibrarySettingsPatch {
                                esde_home: Some(Some(esde_home)),
                                ..Default::default()
                            }),
                            emulators: (overrides_changed || cores_dir.is_some()).then(|| {
                                EmulatorsSettingsPatch {
                                    overrides: overrides_changed.then_some(overrides),
                                    cores_dir: cores_dir.map(Some),
                                    ..Default::default()
                                }
                            }),
                            music: music.map(|folder| MusicSettingsPatch {
                                folder: Some(Some(folder)),
                                ..Default::default()
                            }),
                            ..Default::default()
                        });
                    }
                    Ok(())
                }
                .boxed()
            })),
        ),
        emit: cl!(events => Arc::new(move |progress: EmulationMoveProgress| {
            events.emit(PlayOutEvent::EmulationMoveProgress(progress))
        })),
        log: create_logger("emulation-move"),
        rename: None,
        free_bytes: None,
        same_drive: None,
        progress_every_ms: None,
    }));

    // The favourites list in the Emulation folder (<Emulation>\PlayOut\Favorites\<PC>.json): favourites come back
    // after a reinstall, and ride the Emulation folder sync to paired PCs.
    let favorites_backup = Arc::new(create_favorites_backup(FavoritesBackupDeps {
        library: library.clone(),
        emulation_dir: cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        })),
        // The file is named after it: the name the TypeScript version used.
        pc: crate::host::os::host_name(),
        read_others: cl!(settings => Arc::new(move || settings.get().streaming.sync_favorites)),
        // Not while the Emulation folder is being moved: written to the new place once it stands there.
        paused: Some(cl!(emulation_move => Arc::new(move || emulation_move.moving()))),
        log: create_logger("favorites-file"),
        now: None,
        debounce_ms: None,
    }));
    favorites_backup_ref.set(favorites_backup.clone());

    // The overlay's Friends tab (docs/home-overlay.md, "Friends"): read only while the tab is open; Message opens
    // Steam.
    let friends = Arc::new(create_friends_service(FriendsServiceDeps {
        settings: cl!(settings => Arc::new(move || settings.get())),
        log: create_logger("friends"),
        close_overlay: cl!(overlay => Arc::new(move || {
            let overlay = overlay.clone();
            async move {
                overlay.close_for_outside_window().await;
                Ok(())
            }
            .boxed()
        })),
        open_external: cl!(host => Arc::new(move |url: String| {
            let host = host.clone();
            async move { host.open_external(&url).await }.boxed()
        })),
        get_json: None,
        now: None,
    }));

    // PC Saves (docs/USER-GUIDE.md): the save folders the user chose for games they added, copied to
    // <Emulation>/PC Saves before and after play (with the recompilations' copy machinery); the Emulation folder
    // sync carries them.
    let pc_saves = Arc::new(create_pc_saves_service(PcSavesDeps {
        user_data: user_data.clone(),
        library: library.clone(),
        launcher: launcher.clone(),
        events: events.clone(),
        enabled: cl!(settings => Arc::new(move || settings.get().library.copy_pc_saves)),
        emulation_dir: cl!(settings, user_data => Arc::new(move || {
            emulation_dir_of(&settings.get(), &user_data)
        })),
        own_folders: cl!(host, user_data => Arc::new(move || {
            let exe = host.path(PathName::Exe);
            let exe_dir = resolve_paths().exe_dir;
            let mut folders: Vec<PathBuf> =
                vec![exe.parent().map(Path::to_path_buf).unwrap_or_default()];
            folders.extend(recomp_root_candidates(&exe_dir, &user_data));
            folders.extend(emulator_root_candidates(&exe_dir, &user_data));
            folders
        })),
        hold_sync: Some(cl!(streaming => Arc::new(move || streaming.hold_emulation_sync()))),
        moving: Some(cl!(emulation_move => Arc::new(move || emulation_move.moving()))),
        documents: Some(documents.clone()),
        log: create_logger("pc-saves"),
        known_folders: None,
        machine: None,
        machine_id: None,
        now: None,
        file: None,
        after_play_delay_ms: None,
    }));
    pc_saves_ref.set(pc_saves.clone());

    // Compress games automatically (Settings › Convert): a PC game that just finished installing goes through the
    // Upgrade menu's Compress game, one at a time, once nothing else is busy (upgrades/auto_compress.rs).
    let auto_compress_checks = Arc::new(create_auto_compress_checks(AutoCompressCheckDeps {
        running_game_id: cl!(launcher => Arc::new(move || {
            launcher.running().map(|running| running.game_id.clone())
        })),
        tracked_game_ids: cl!(installs => Arc::new(move || installs.tracked_game_ids())),
        downloading_game_ids: cl!(install_queue => Arc::new(move || {
            install_queue
                .list()
                .into_iter()
                .filter(|e| e.state == InstallQueueEntryState::Active)
                .map(|e| e.game_id)
                .collect::<Vec<String>>()
        })),
        emulation_moving: cl!(emulation_move => Arc::new(move || emulation_move.moving())),
        upgrade_running: cl!(upgrades => Arc::new(move || upgrades.any_busy())),
        convert_running: cl!(convert => Arc::new(move || {
            let convert = convert.clone();
            async move { convert.status().await.running }.boxed()
        })),
        steam_app_id: Arc::new(|game: &Game| steam_app_id_of(game)),
        read_file: None,
    }));
    let auto_compress = Arc::new(create_auto_compress_service(AutoCompressDeps {
        enabled: cl!(settings => Arc::new(move || settings.get().library.auto_compress_games)),
        library: library.clone(),
        upgrades: upgrades.clone(),
        // `...autoCompressChecks`: the three reasons.
        busy_reason: cl!(auto_compress_checks => Arc::new(move || {
            let checks = auto_compress_checks.clone();
            async move { checks.busy_reason().await }.boxed()
        })),
        game_wait_reason: cl!(auto_compress_checks => Arc::new(move |game: &Game| {
            let (checks, game) = (auto_compress_checks.clone(), game.clone());
            async move { checks.game_wait_reason(&game).await }.boxed()
        })),
        stop_reason: cl!(auto_compress_checks => Arc::new(move |game: &Game| {
            let (checks, game) = (auto_compress_checks.clone(), game.clone());
            async move { checks.stop_reason(&game).await }.boxed()
        })),
        folder_activity: Arc::new(|dir: &Path| {
            let dir = dir.to_path_buf();
            async move { folder_activity(&dir).await }.boxed()
        }),
        folder_created_at: Arc::new(|dir: &Path| {
            let dir = dir.to_path_buf();
            async move { folder_created_at(&dir).await }.boxed()
        }),
        log: create_logger("auto-compress"),
        now: None,
        retry_ms: None,
        max_wait_ms: None,
        poll_ms: None,
        settle_ms: None,
    }));
    auto_compress_ref.set(auto_compress.clone());
    let _ = events.on(
        PlayOutEventName::InstallProgress,
        cl!(auto_compress => move |event: &PlayOutEvent| {
            if let PlayOutEvent::InstallProgress(p) = event {
                if p.state == InstallState::Done {
                    auto_compress.install_finished(&p.game_id);
                }
            }
        }),
    );
    let _ = events.on(
        PlayOutEventName::LibraryChanged,
        cl!(auto_compress => move |event: &PlayOutEvent| {
            if let PlayOutEvent::LibraryChanged(change) = event {
                if matches!(
                    change.reason,
                    LibraryChangedReason::Scan
                        | LibraryChangedReason::Update
                        | LibraryChangedReason::Import
                ) {
                    auto_compress.library_changed();
                }
            }
        }),
    );
    let _ = scan.on_new_games(
        cl!(auto_compress => move |id: SourceId, game_ids: &[String]| {
            auto_compress.new_games(id, game_ids)
        }),
    );
    let _ = scan.on_source_scanned(
        cl!(auto_compress => move |id: SourceId| auto_compress.source_scanned(id)),
    );

    // A move of the Emulation folder that PlayOut closed during is finished or undone before anything can start a
    // new one: started before the window can ask (moving() is true meanwhile: a move, the offer and launches wait
    // or refuse).
    let emulation_recovered = if cli.mock {
        None
    } else {
        Some(tokio::spawn(cl!(emulation_move, log => async move {
            if let Err(err) = caught(emulation_move.recover()).await {
                log.warn(&format!("Emulation folder move recovery failed: {err:#}"));
            }
        })))
    };

    let handlers = Arc::new(create_handlers(AppServices {
        emulation_move: Some(emulation_move.clone()),
        controller_wake: controller_wake.clone(),
        metadata_cloud: metadata_cloud_service.clone(),
        local_delete: local_delete.clone(),
        steam_dlc: steam_dlc.clone(),
        upgrades: upgrades.clone(),
        storage_drives: cl!(upgrades_ps => Arc::new(move || {
            let ps = upgrades_ps.clone();
            async move { list_fixed_drives(&*ps).await }.boxed()
        })),
        ps3_updates: ps3_updates.clone(),
        convert: convert.clone(),
        settings: settings.clone(),
        library: library.clone(),
        providers: providers.clone(),
        scan: scan.clone(),
        emulation: emulation.clone(),
        emulator_setup: emulator_setup.clone(),
        launcher: launcher.clone(),
        metadata: metadata.clone(),
        image_cache: image_cache.clone(),
        steam_screenshots: steam_screenshots.clone(),
        system: system.clone(),
        peer_party: peer_party.clone(),
        peer_party_overlay: peer_party_overlay.clone(),
        recomp: recomp.clone(),
        pc_saves: pc_saves.clone(),
        vr_mods: vr_mods.clone(),
        streaming: streaming.clone(),
        overlay: overlay.clone(),
        friends: friends.clone(),
        web_viewer: web_viewer.clone(),
        steam_tags: Some(steam_tags.clone()),
        ratings: Some(ratings.clone()),
        accounts: accounts.clone(),
        achievements: achievements.clone(),
        install_sizes: install_sizes.clone(),
        installs: installs.clone(),
        updates: updates.clone(),
        events: events.clone(),
        log: create_logger("ipc"),
        window: window.clone(),
        exit_app: cl!(close_to_tray => Arc::new(move || close_to_tray.exit())),
        show_touch_keyboard: Arc::new(|| show_touch_keyboard().boxed()),
        // Created further down (it needs the system poll); absent in screenshot and scan runs.
        window_park: Some(AppServicesWindowPark {
            set_hold: cl!(window_park => Arc::new(move |hold: bool| {
                if let Some(park) = window_park.get() {
                    park.set_hold(hold);
                }
            })),
            set_resume_state: cl!(window_park => Arc::new(move |state| {
                if let Some(park) = window_park.get() {
                    park.set_resume_state(Some(state));
                }
            })),
            take_resume_state: cl!(window_park => Arc::new(move || {
                window_park.get().and_then(|park| park.take_resume_state())
            })),
            take_notices: cl!(window_park => Arc::new(move || {
                window_park
                    .get()
                    .map(|park| park.take_notices())
                    .unwrap_or_default()
            })),
        }),
    }));
    register_ipc(handlers.clone(), RegisterIpcOptions::default());

    let start_system_polling: Arc<dyn Fn() + Send + Sync> = cl!(system, events => Arc::new(move || {
        system.start(cl!(events => Arc::new(move |status: SystemStatus| {
            events.emit(PlayOutEvent::SystemStatus(status))
        })), None);
    }));
    start_system_polling();
    // Hidden to the tray nothing on the main window shows the status: the poll pauses (its PowerShell host closes
    // on its own once idle, a minute later, without dropping a probe or volume change still running) and starts
    // again, with a fresh status at once, when the window shows. A status() call meanwhile (the overlay's battery)
    // still answers and still reaches the overlay, starting the host for that moment.
    // (`system.pause ? system.pause() : system.stop()`: a system service without a pause of its own stops.)
    let pause_system_polling: Arc<dyn Fn() + Send + Sync> =
        cl!(system => Arc::new(move || system.pause()));
    if let Some(win) = &main_browser_window {
        let _ = win.on(
            cl!(overlay, pause_system_polling, start_system_polling => move |event: &WindowEvent| {
                match event {
                    WindowEvent::Hide => {
                        if !overlay.overlay_state().open {
                            pause_system_polling();
                        }
                    }
                    WindowEvent::Show => start_system_polling(),
                    _ => {}
                }
            }),
        );
    }
    // The main window's page unloaded (parked, below) or hidden to the tray: the poll is paused, but it runs while
    // the overlay is open (its tiles show the status) and pauses again when the overlay closes.
    {
        let follow = follow_overlay_for_status_poll(FollowOverlayForStatusPollOptions {
            main_page_away: cl!(window_park, window => Box::new(move || {
                window_park
                    .get()
                    .is_some_and(|park| park.state() == ParkState::Parked)
                    || !window.is_visible()
            })),
            start: cl!(start_system_polling => Box::new(move || start_system_polling())),
            pause: cl!(pause_system_polling => Box::new(move || pause_system_polling())),
        });
        let _ = events.on(
            PlayOutEventName::OverlayState,
            move |event: &PlayOutEvent| {
                if let PlayOutEvent::OverlayState(state) = event {
                    follow(state.open);
                }
            },
        );
    }

    // Main window parking (window_park.rs, ARCHITECTURE.md "Main window parking"): out of sight for a game
    // (minimised at its start, or by the user while it runs) or hidden to the tray, the main window's page is
    // unloaded after a grace delay, freeing its renderer and GPU memory; it loads again when the window comes back.
    // Never in screenshot or scan runs, which must keep their page.
    let app_quitting = Arc::new(AtomicBool::new(false));
    let _ = host.state().on_before_quit(cl!(app_quitting => move || {
        app_quitting.store(true, Ordering::SeqCst);
        false
    }));
    let park_timers: Arc<Mutex<Vec<AbortHandle>>> = Arc::new(Mutex::new(Vec::new()));
    let cancel_park_timers: Arc<dyn Fn() + Send + Sync> = cl!(park_timers => Arc::new(move || {
        for timer in park_timers.lock().drain(..) {
            timer.abort();
        }
    }));
    let game_active: Arc<dyn Fn() -> bool + Send + Sync> = cl!(launcher, streaming => Arc::new(move || {
        launcher.running().is_some() || streaming.stream_active()
    }));
    let parked_from_pid = Arc::new(AtomicU32::new(0));
    let resume_started_at = Arc::new(AtomicI64::new(0));
    let park: Option<Arc<WindowPark>> = if cli.screenshot.is_some()
        || cli.scan_report.is_some()
        || main_browser_window.is_none()
    {
        None
    } else {
        Some(Arc::new(create_window_park(WindowParkDeps {
            out_of_sight: cl!(window => Box::new(move || window.is_minimized() || !window.is_visible())),
            hidden_to_tray: cl!(close_to_tray => Box::new(move || close_to_tray.is_hidden())),
            game_active: cl!(game_active => Box::new(move || game_active())),
            blocked: cl!(window, app_quitting => Box::new(move || {
                let Some(w) = window.get() else {
                    return Some("no window".to_string());
                };
                if app_quitting.load(Ordering::SeqCst) {
                    return Some("quitting".to_string());
                }
                if open_dialog_count() > 0 {
                    return Some("a file dialog is open".to_string());
                }
                // A store sign-in window (accounts/auth_window.rs) is the main window's child and reports to its
                // page.
                if w
                    .child_windows()
                    .iter()
                    .any(|c| !c.is_destroyed() && c.is_visible())
                {
                    return Some("a sign-in window is open".to_string());
                }
                if w.is_devtools_open() {
                    return Some("devtools are open".to_string());
                }
                None
            })),
            before_park: cl!(events, web_viewer, overlay, metadata => Box::new(move || {
                prepare_main_page_unload(&PrepareMainPageUnloadOptions {
                    announce: cl!(events => Box::new(move || {
                        events.emit(PlayOutEvent::WindowParking(EmptyPayload {}))
                    })),
                    close_web_viewer: cl!(web_viewer => Box::new(move || web_viewer.close())),
                    stop_capture: cl!(overlay => Box::new(move || overlay.stop_capture())),
                    stop_hltb_times: cl!(metadata => Box::new(move || metadata.stop_hltb_times())),
                })
            })),
            // The page's last event before the unload: its unload saves are skipped (the backend refuses the parked
            // page's).
            before_unload: Some(cl!(events => Box::new(move || {
                events.emit(PlayOutEvent::WindowUnloading(EmptyPayload {}))
            }))),
            load_parked: cl!(window, parked_from_pid => Box::new(move || {
                parked_from_pid.store(
                    window.get().map(|w| w.page_process_id()).unwrap_or(0),
                    Ordering::SeqCst,
                );
                let window = window.clone();
                async move { window.park().await }.boxed()
            })),
            load_app: cl!(window => Box::new(move || {
                let window = window.clone();
                async move { window.unpark().await }.boxed()
            })),
            after_parked: Some(cl!(
                window, overlay, pause_system_polling, local_players, steam_screenshots, ratings,
                cancel_park_timers, park_timers, memory_log, parked_from_pid => Box::new(move || {
                    // No way "back" to the app page from the parked one, nor a cached copy of it kept.
                    if let Some(w) = window.get() {
                        w.clear_history();
                    }
                    // The status poll's PowerShell host closes once idle. Not while the overlay is open: its tiles
                    // show the status (it pauses when the overlay closes, above).
                    if !overlay.overlay_state().open {
                        pause_system_polling();
                    }
                    // The caches that are otherwise let go after a quiet spell go now.
                    local_players.trim();
                    steam_screenshots.trim();
                    ratings.trim();
                    clear_steam_caches();
                    cancel_park_timers();
                    // A full collection returns their pages; skipped while the overlay is open (a pause could show
                    // in it).
                    let collect = cl!(overlay => move || {
                        if !overlay.overlay_state().open {
                            full_gc();
                        }
                    });
                    let mut timers = park_timers.lock();
                    timers.push(set_timeout(1_500, collect.clone()));
                    timers.push(set_timeout(3_500, collect));
                    timers.push(set_timeout(
                        15_000,
                        cl!(window, memory_log, parked_from_pid => move || {
                            let pid = window.get().map(|w| w.page_process_id()).unwrap_or(0);
                            memory_log.note(
                                if pid != 0 && pid == parked_from_pid.load(Ordering::SeqCst) {
                                    "main window parked, same renderer process"
                                } else {
                                    "main window parked"
                                },
                            );
                        }),
                    ));
                })
            )),
            on_resume: Some(cl!(
                cancel_park_timers, resume_started_at, window, start_system_polling => Box::new(move || {
                    cancel_park_timers();
                    resume_started_at.store(now_ms(), Ordering::SeqCst);
                    window.set_background_throttling(false);
                    start_system_polling();
                })
            )),
            after_resumed: Some(
                cl!(window, memory_log, resume_started_at => Box::new(move || {
                    if let Some(w) = window.get() {
                        w.clear_history();
                    }
                    memory_log.note(&format!(
                        "main window back (page loaded in {} ms)",
                        now_ms() - resume_started_at.load(Ordering::SeqCst)
                    ));
                })),
            ),
            on: cl!(events => Box::new(
                move |channel: ParkedNoticeChannel, listener: ParkedEventListener| {
                    events.on(channel.event_name(), move |event: &PlayOutEvent| listener(event))
                }
            )),
            log: create_logger("window-park"),
            now: None,
            grace_ms: None,
            park_again_after_ms: None,
            flush_ms: None,
            poll_ms: None,
            retry_ms: None,
            notice_wait_ms: None,
            hold_max_ms: None,
        })))
    };
    if let Some(park) = &park {
        window_park.set(park.clone());
    }
    if let (Some(park), Some(win)) = (&park, &main_browser_window) {
        let away: Arc<dyn Fn() + Send + Sync> = cl!(park, window, close_to_tray, game_active => Arc::new(move || {
            park.away();
            // Out of sight for a game or the tray: the web view may throttle the page and drop its tiles until
            // it is parked (or held). Checked a moment later: the tray marks itself hidden only after the
            // window hid.
            detach(cl!(window, close_to_tray, game_active => async move {
                // PORT-NOTE: the original's setImmediate ran after the hiding code returned. This task runs on
                // another thread than the window's, so a short wait stands in for "after it".
                tokio::time::sleep(Duration::from_millis(50)).await;
                if (window.is_minimized() || !window.is_visible())
                    && (close_to_tray.is_hidden() || game_active())
                {
                    window.set_background_throttling(true);
                }
            }));
        }));
        let back: Arc<dyn Fn() + Send + Sync> = cl!(park, window => Arc::new(move || {
            window.set_background_throttling(false);
            park.back();
        }));
        let _ = win.on(
            cl!(park, window, away, back, host => move |event: &WindowEvent| {
                match event {
                    WindowEvent::Minimize | WindowEvent::Hide => away(),
                    WindowEvent::Restore | WindowEvent::Show => back(),
                    // A minimised window can be activated without being restored (a launcher's window closing): only a
                    // focus on a window that is shown counts as a return.
                    WindowEvent::Focus => {
                        if !window.is_minimized() && window.is_visible() {
                            back();
                        }
                    }
                    // A hold the page set goes with the page (a reload, a crash, our own park).
                    WindowEvent::DidStartNavigation {
                        is_main_frame,
                        is_same_document,
                        ..
                    } => {
                        if *is_main_frame && !*is_same_document {
                            park.page_reset();
                        }
                    }
                    WindowEvent::RenderProcessGone { .. } => park.page_reset(),
                    // The resumed app page committed: events reach it again from here (not only once App asks for its
                    // notices).
                    WindowEvent::DidNavigate { url } => {
                        if is_app_url(Some(url.as_str()), Some(host.app_url().as_str())) {
                            park.app_committed();
                        }
                    }
                    _ => {}
                }
            }),
        );
        // A game started from the overlay while PlayOut was already away.
        let _ = events.on(
            PlayOutEventName::SessionStarted,
            cl!(window, away => move |_event: &PlayOutEvent| {
                if window.is_minimized() || !window.is_visible() {
                    away();
                }
            }),
        );
        let _ = host.state().subscribe(
            cl!(park, cancel_park_timers => Arc::new(move |event: &HostEvent| {
                if matches!(event, HostEvent::WillQuit) {
                    cancel_park_timers();
                    park.dispose();
                }
            })),
        );
    }
    // No PowerShell probes while the machine sleeps; a fresh status right after it wakes up. Install watches pause
    // too, without the sleep counting towards their timeout.
    // The game freezes first: Windows gives the suspend notification only a moment. On Modern Standby PCs the
    // power button locks the screen before Windows reports sleep, so the lock freezes it too (and the unlock thaws
    // it).
    let _ = host.state().subscribe(cl!(
        sleep_wake, system, installs, streaming, overlay, window_park, main_browser_window,
        start_system_polling, close_to_tray, window, host, diag => Arc::new(move |event: &HostEvent| {
            match event {
                HostEvent::LockScreen => {
                    // Called here, not inside the task: the signals count in the order they arrive.
                    detach(sleep_wake.on_sleep());
                }
                HostEvent::UnlockScreen => {
                    detach(sleep_wake.on_unlock());
                }
                HostEvent::Suspend => {
                    detach(sleep_wake.on_sleep());
                    system.stop();
                    installs.pause();
                    // Hosting closes its listeners, port forwarding and Sunshine; the network is gone while asleep
                    // anyway.
                    streaming.suspend();
                    overlay.suspend();
                }
                HostEvent::Resume => {
                    detach(sleep_wake.on_wake());
                    // Only while the status shows: not while hidden to the tray, minimised or parked for a game (a
                    // minimised window still counts as visible), unless the overlay is open. The window showing,
                    // the return from parking or the overlay opening starts it otherwise.
                    let live = main_browser_window
                        .as_ref()
                        .filter(|win| !win.is_destroyed());
                    let no_window = live.is_none();
                    if status_poll_after_wake(StatusPollAfterWakeOptions {
                        no_window,
                        parked: window_park
                            .get()
                            .is_some_and(|park| park.state() == ParkState::Parked),
                        visible: live.is_some_and(|win| win.is_visible()),
                        minimized: live.is_some_and(|win| win.is_minimized()),
                        overlay_open: overlay.overlay_state().open,
                    }) {
                        start_system_polling();
                    }
                    installs.resume();
                    streaming.resume();
                    // The controller reader starts again and the power limits are written again (sleep resets
                    // them).
                    overlay.resume();
                }
                HostEvent::SecondInstance { .. } => close_to_tray.show(),
                HostEvent::Activate => {
                    if host.all_windows().is_empty() {
                        window.focus();
                    }
                }
                HostEvent::WindowAllClosed => host.quit(),
                HostEvent::WillQuit => close_to_tray.dispose(),
                _ => {}
            }
        })
    ));
    // The hidden overlay window keeps 'window-all-closed' from firing: the main window closing for good is the
    // quit.
    if let Some(win) = &main_browser_window {
        let _ = win.on(cl!(host => move |event: &WindowEvent| {
            if matches!(event, WindowEvent::Closed) {
                host.quit();
            }
        }));
    }

    // --- the closing saves ------------------------------------------------------
    let quitting = Arc::new(AtomicBool::new(false));
    // Set just before the closing saves' own quit: only that quit, or one after it, may end PlayOut.
    let closing_saves_done = Arc::new(AtomicBool::new(false));
    let _ = host.state().on_before_quit(cl!(
        host, cli, log, diag, saved_stores, close_to_tray, launcher, install_queue, installs, system,
        metadata, ratings, local_players, peer_party, recomp, vr_mods, ps3_updates, auto_trim,
        auto_compress, emulation_move, convert, emulator_setup, steam_tags, steam_screenshots,
        achievements, metadata_cloud_service, game_database, accounts, install_sizes, steam_dlc,
        favorites_backup, upgrades, upgrades_ps, upgrades_measure_ps, sleep_wake, overlay, streaming,
        quitting, closing_saves_done => move || {
            // A real quit (tray Quit, an update install, Exit with Minimize to tray off): the window closes from
            // now on.
            close_to_tray.mark_quitting();
            if closing_saves_done.load(Ordering::SeqCst) {
                return false;
            }
            // Every quit request while the closing saves run is held back, not only the first: the overlay window
            // closing below ('window-all-closed', the main window's 'closed') asks again, and letting that one
            // through ended PlayOut mid-write (the saves lost, a temp file left per store).
            if quitting.swap(true, Ordering::SeqCst) {
                return true;
            }
            // A backstop: should a service below fail while stopping (the saves' chain then never starts) or the
            // chain never settle, PlayOut still quits instead of holding back every later quit for good. Longer
            // than the slowest step (30 s) plus the last save pass, so it never cuts real saves short.
            set_timeout(
                CLOSE_BACKSTOP_MS,
                cl!(closing_saves_done, log, host => move || {
                    if closing_saves_done.swap(true, Ordering::SeqCst) {
                        return;
                    }
                    log.error("closing: the closing saves did not finish; quitting anyway");
                    host.quit();
                }),
            );
            launcher.dispose();
            // The queue first: the watch and the download ending below must not move it on, so the next run
            // resumes them.
            let queue_saved = install_queue.dispose();
            installs.dispose();
            system.stop();
            metadata.dispose();
            ratings.dispose();
            local_players.dispose();
            peer_party.dispose();
            recomp.dispose();
            vr_mods.dispose();
            ps3_updates.dispose();
            auto_trim.dispose();
            auto_compress.dispose();
            // A move of the Emulation folder under way stops (a copy is undone; a rename switches or goes back) and
            // is waited for below; one cut short anyway is finished or undone at the next start (its journal).
            emulation_move.cancel();
            // A conversion running stops, and none starts any more (one still being checked never runs): the Xbox
            // helper (or converter) is killed and its unfinished output removed, the original left as it was
            // (bounded, awaited below).
            let convert_stopped = convert.close();
            // A background PCSX2 game list scan closes PCSX2 and puts its settings back (bounded, awaited below).
            let emulator_setup_stopped = emulator_setup.dispose();
            steam_tags.dispose();
            steam_screenshots.dispose();
            achievements.dispose();
            // Each save on the way out is traced: a file that is not saved at closing shows here, with how far it
            // got.
            diag.line("closing: saving settings, library, sessions, accounts and sizes");
            let closing = ClosingSaves {
                diag: diag.clone(),
                log: log.clone(),
                stores: saved_stores.clone(),
            };
            let mock = cli.mock;
            detach(cl!(
                host, log, closing_saves_done, metadata_cloud_service, game_database, accounts,
                install_sizes, steam_dlc, favorites_backup, upgrades, upgrades_ps,
                upgrades_measure_ps, emulation_move, sleep_wake, overlay, streaming => async move {
                    let chain = async {
                        tokio::join!(
                            // Right away, so a service that is slow to stop below does not hold what is already
                            // known back.
                            closing.save_stores(""),
                            closing.saved(
                                "metadata cloud",
                                async move { metadata_cloud_service.dispose().await },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            closing.saved(
                                "game database",
                                async move { game_database.dispose().await },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            closing.saved(
                                "accounts",
                                async move { accounts.dispose().await },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            closing.saved(
                                "sizes",
                                async move { install_sizes.dispose().await },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            closing.saved(
                                "steam dlc plans",
                                async move { steam_dlc.dispose().await },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            // The favourites list in the Emulation folder, with the last changes (mock runs never
                            // wrote one).
                            closing.saved(
                                "favourites file",
                                async move {
                                    if mock {
                                        return Ok(());
                                    }
                                    favorites_backup.flush().await?;
                                    favorites_backup.dispose();
                                    Ok::<(), anyhow::Error>(())
                                },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            // The PowerShell hosts close after it, also when it ran out of time.
                            async {
                                closing
                                    .saved(
                                        "upgrades",
                                        async move { upgrades.dispose().await },
                                        CLOSE_STEP_TIMEOUT_MS,
                                    )
                                    .await;
                                upgrades_ps.dispose();
                                upgrades_measure_ps.dispose();
                            },
                            closing.saved("install queue", queue_saved, CLOSE_STEP_TIMEOUT_MS),
                            closing.saved(
                                "emulator setup",
                                emulator_setup_stopped,
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            closing.saved("conversion", convert_stopped, CLOSE_STEP_TIMEOUT_MS),
                            closing.saved(
                                "emulation folder move",
                                async move { emulation_move.idle().await },
                                30_000
                            ),
                            // Stops the controller reader and puts the power settings back as they were before
                            // PlayOut changed them. A game frozen for sleep runs again first (through the overlay's
                            // native host, closed right after).
                            closing.saved(
                                "overlay",
                                async move {
                                    let _ = sleep_wake.dispose().await;
                                    overlay.dispose().await
                                },
                                CLOSE_STEP_TIMEOUT_MS
                            ),
                            // Closes the host service and Sunshine and removes the router's port forwarding; never
                            // holds the exit long.
                            closing.saved(
                                "streaming",
                                async move { streaming.dispose().await },
                                5000
                            ),
                        );
                        // Last, and awaited: whatever the services above changed while stopping (a session ended, a
                        // setting put back).
                        closing.save_stores(" (after the services stopped)").await;
                    };
                    // `.catch((err) => log.error('flush failed', err))`: no step fails (each is bounded and
                    // traced); a panic in one is what is left to report.
                    if let Err(panic) = catch_panic_async(chain).await {
                        log.error(&format!("flush failed: {}", panic_text(&*panic)));
                    }
                    closing_saves_done.store(true, Ordering::SeqCst);
                    host.quit();
                }
            ));
            true
        }
    ));

    window.when_loaded().await;

    // PlayOut's own Emulation folder (keys and BIOS files for Convert, its roms folder the ROM folder), unless one
    // is chosen: made before any ROM scan (--scan's too), which would otherwise find no ROM folder on a new
    // install. A move of the Emulation folder that PlayOut closed during is finished or undone first.
    if let Some(recovered) = emulation_recovered {
        let _ = recovered.await;
    }
    if !cli.mock {
        let _ = ensure_default_emulation_dir(EnsureEmulationDirDeps {
            settings: settings.clone(),
            user_data: user_data.clone(),
            system_ids: emulation
                .systems()
                .into_iter()
                .map(|system| system.id)
                .collect(),
            log: create_logger("emulation-dir"),
            documents_default: Some(documents_emulation.clone()),
        })
        .await;
    }
    // Favourites from the Emulation folder's list (a reinstall: back as the games come back), then the list
    // written.
    if !cli.mock {
        detach(cl!(favorites_backup => async move {
            let _ = favorites_backup.start().await;
        }));
        // Only changes that can touch a favourite (a toggle, games added or removed); metadata and play sessions
        // cannot.
        let _ = events.on(
            PlayOutEventName::LibraryChanged,
            cl!(favorites_backup => move |event: &PlayOutEvent| {
                let PlayOutEvent::LibraryChanged(change) = event else {
                    return;
                };
                if matches!(
                    change.reason,
                    LibraryChangedReason::Metadata | LibraryChangedReason::Session
                ) {
                    return;
                }
                favorites_backup.note_library_changed(matches!(
                    change.reason,
                    LibraryChangedReason::Scan | LibraryChangedReason::Import
                ));
            }),
        );
        let last_emulation_dir =
            Arc::new(Mutex::new(emulation_dir_of(&settings.get(), &user_data)));
        let _ = settings.on_change(cl!(favorites_backup, user_data => move |next| {
            let dir = emulation_dir_of(next, &user_data);
            let mut last = last_emulation_dir.lock();
            if dir == *last {
                return;
            }
            *last = dir;
            drop(last);
            favorites_backup.note_library_changed(true);
        }));
    }

    // The user's own filters follow their games to a new id (favorites/custom_filters_follow.rs): a card moved or
    // absorbed at once, a re-found manual game or ROM once the library settles after a scan; the keys that find
    // them again are recorded as games are put in a filter.
    {
        let follow_timer: Arc<Mutex<Option<AbortHandle>>> = Arc::new(Mutex::new(None));
        let follow: Arc<dyn Fn(Option<&IndexMap<String, String>>) + Send + Sync> = cl!(settings, library => Arc::new(move |moved_to: Option<&IndexMap<String, String>>| {
            let filters = settings.get().library.custom_filters.clone();
            if filters.is_empty() {
                return;
            }
            if let Some(next) = follow_custom_filters(&filters, &library.games(), moved_to) {
                settings.update(&SettingsPatch {
                    library: Some(LibrarySettingsPatch {
                        custom_filters: Some(next),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            }
        }));
        let follow_soon: Arc<dyn Fn() + Send + Sync> = cl!(follow_timer, follow => Arc::new(move || {
            let mut timer = follow_timer.lock();
            if let Some(pending) = timer.take() {
                pending.abort();
            }
            *timer = Some(set_timeout(
                1500,
                cl!(follow_timer, follow => move || {
                    *follow_timer.lock() = None;
                    follow(None);
                }),
            ));
        }));
        let _ = events.on(
            PlayOutEventName::LibraryChanged,
            cl!(follow, follow_soon => move |event: &PlayOutEvent| {
                let PlayOutEvent::LibraryChanged(change) = event else {
                    return;
                };
                match change.moved_to.as_ref().filter(|moved| !moved.is_empty()) {
                    Some(moved) => follow(Some(moved)),
                    None => {
                        if !matches!(
                            change.reason,
                            LibraryChangedReason::Metadata | LibraryChangedReason::Session
                        ) {
                            follow_soon();
                        }
                    }
                }
            }),
        );
        // PORT-NOTE: the original compared the filter list by identity (the settings store hands out a new array
        // only when the filters changed); the lists are compared by value here, which follows on the same changes.
        let last_filters = Arc::new(Mutex::new(settings.get().library.custom_filters.clone()));
        let _ = settings.on_change(cl!(follow_soon => move |next| {
            let mut last = last_filters.lock();
            if next.library.custom_filters == *last {
                return;
            }
            *last = next.library.custom_filters.clone();
            drop(last);
            follow_soon();
        }));
        follow_soon();
    }

    let app = Arc::new(App {
        host: host.clone(),
        cli: cli.clone(),
        caps: caps.clone(),
        user_data: user_data.clone(),
        diag: diag.clone(),
        memory_log: memory_log.clone(),
        settings: settings.clone(),
        library_store: library_store.clone(),
        sessions_store: sessions_store.clone(),
        events: events.clone(),
        library: library.clone(),
        metadata_cloud: metadata_cloud_service.clone(),
        game_database: game_database.clone(),
        image_cache: image_cache.clone(),
        emulator_setup: emulator_setup.clone(),
        emulation: emulation.clone(),
        providers: providers.clone(),
        metadata: metadata.clone(),
        ratings: ratings.clone(),
        local_players: local_players.clone(),
        steam_tags: steam_tags.clone(),
        steam_screenshots: steam_screenshots.clone(),
        achievements: achievements.clone(),
        install_sizes: install_sizes.clone(),
        scan: scan.clone(),
        system: system.clone(),
        window: window.clone(),
        web_viewer: web_viewer.clone(),
        close_to_tray: close_to_tray.clone(),
        launcher: launcher.clone(),
        overlay: overlay.clone(),
        sleep_wake: sleep_wake.clone(),
        controller_wake: controller_wake.clone(),
        peer_party: peer_party.clone(),
        peer_party_overlay: peer_party_overlay.clone(),
        recomp: recomp.clone(),
        vr_mods: vr_mods.clone(),
        ps3_updates: ps3_updates.clone(),
        install_queue: install_queue.clone(),
        streaming: streaming.clone(),
        accounts: accounts.clone(),
        installs: installs.clone(),
        steam_dlc: steam_dlc.clone(),
        upgrades: upgrades.clone(),
        updates: updates.clone(),
        convert: convert.clone(),
        auto_trim: auto_trim.clone(),
        local_delete: local_delete.clone(),
        emulation_move: emulation_move.clone(),
        favorites_backup: favorites_backup.clone(),
        friends: friends.clone(),
        pc_saves: pc_saves.clone(),
        auto_compress: auto_compress.clone(),
        window_park: park.clone(),
        handlers: handlers.clone(),
    });

    if let Some(target) = &cli.scan_report {
        write_scan_report(&host, &scan, &library, &events, Path::new(target), &log).await?;
        if cli.screenshot.is_none() {
            host.quit();
            return Ok(Some(app));
        }
    }

    if let Some(target) = &cli.screenshot {
        take_screenshot(window.get(), Path::new(target)).await?;
        host.quit();
        return Ok(Some(app));
    }

    detach(sync_steam_hidden());
    detach(sync_gog_hidden());
    // ROM counts from RetroAchievements (the account check, new ROMs, ROMs played since, the recently played
    // list); Steam's, GOG's and Epic's follow the owned imports below (or the rescans'). Installed recompilations
    // without counts yet.
    achievements.kick_retro(Some(0));
    detach(cl!(achievements => async move {
        let _ = achievements.recomp_changed(None).await;
    }));

    // Refresh installed games in the background for sources that already have games, then the owned lists of the
    // signed-in store accounts the rescan did not cover (the per-source import after each scan handles the rest,
    // so no store is imported twice at startup). The ROM folder is always among them while one is set
    // (startup_scan_sources). (PlayOut's own Emulation folder, with the roms folder the ROM scan reads, was made
    // above, before --scan.)
    // First-time emulator setup (until every emulator is installed), then the folder settings and BIOS links: in
    // the background. A mock run never downloads anything, and a development run (its root would be the build's
    // target folder) only with PLAYOUT_EMULATOR_SETUP=1; Settings > Emulators can still install by hand.
    if caps.emulator_setup
        && !cli.mock
        && (host.is_packaged() || std::env::var("PLAYOUT_EMULATOR_SETUP").as_deref() == Ok("1"))
    {
        detach(cl!(emulator_setup => async move {
            let _ = emulator_setup.startup().await;
        }));
    }
    let sources_with_games = startup_scan_sources(&library.games(), &settings.get());
    {
        let mock = cli.mock;
        let caps = caps.clone();
        set_timeout(
            4000,
            cl!(
                streaming, overlay, peer_party, settings, scan, install_queue, install_sizes, metadata,
                ratings, local_players, steam_tags, steam_screenshots, accounts, log => move || {
                    // A mock run shows the renderer's fake Streaming: no host service, port forwarding or
                    // discovery of its own (a real PlayOut may be running beside it on the same ports).
                    if !mock && caps.streaming {
                        detach(cl!(streaming, log => async move {
                            if let Err(err) = streaming.start().await {
                                log.error(&format!("streaming start failed: {err:#}"));
                            }
                        }));
                    }
                    // A mock run never touches the controllers, Steam, Game Bar or the power settings.
                    if !mock && caps.overlay {
                        overlay.start();
                    }
                    // Offline Mode's PeerParty: a newer nightly build is looked for at most once a day (never at
                    // Play).
                    if !mock && caps.offline_mode && settings.get().library.offline_mode {
                        detach(cl!(peer_party, log => async move {
                            if let Err(err) = peer_party.refresh_offline(None).await {
                                log.warn(&format!("PeerParty Offline: {err}"));
                            }
                        }));
                    }
                    detach(async move {
                        if !sources_with_games.is_empty() {
                            let sources: Vec<SourceId> = sources_with_games.iter().copied().collect();
                            if let Err(err) = scan.run(Some(sources), None).await {
                                log.error(&format!("startup scan failed: {err:#}"));
                            }
                        }
                        // After the rescan: a game the store finished while PlayOut was closed is installed now
                        // and leaves the queue.
                        detach(cl!(install_queue => async move {
                            install_queue.begin().await;
                        }));
                        // Every game's size, installed or not, once per run (games update, so last run's sizes
                        // may be out of date): after the rescan, so games installed since the last run are
                        // measured as installed.
                        detach(cl!(install_sizes => async move {
                            let _ = install_sizes.scan_all().await;
                        }));
                        // HowLongToBeat times found before Solo times were read: looked up once more, in the
                        // background.
                        detach(cl!(metadata, log => async move {
                            if let Err(err) = metadata.backfill_hltb().await {
                                log.error(&format!("hltb backfill failed: {err:#}"));
                            }
                        }));
                        // Games matched by name are not re-checked in the background (their metadata changes when
                        // the user refreshes it), with one exception, once per library: the ROM games matched
                        // before a ROM's console counted whose recorded match is an edition's record or another
                        // year's same-titled game are scraped again.
                        detach(cl!(metadata, log => async move {
                            if let Err(err) = metadata.recheck_console_matches().await {
                                log.error(&format!("match re-check failed: {err:#}"));
                            }
                        }));
                        ratings.kick();
                        local_players.kick();
                        steam_tags.kick();
                        steam_screenshots.kick();
                        let signed_in: Vec<SourceId> = accounts
                            .get_accounts()
                            .await
                            .into_iter()
                            .filter(|a| {
                                a.supported
                                    && a.signed_in
                                    && !sources_with_games.contains(&SourceId::from(a.source))
                            })
                            .map(|a| SourceId::from(a.source))
                            .collect();
                        if !signed_in.is_empty() {
                            if let Err(err) = accounts.import_owned(&signed_in).await {
                                log.error(&format!("startup owned import failed: {err:#}"));
                            }
                        }
                    });
                }
            ),
        );
    }
    Ok(Some(app))
}

/// What a closing step's task resolved with: nothing, or a result whose error is traced.
trait ClosingOutcome {
    fn into_outcome(self) -> Result<(), String>;
}

impl ClosingOutcome for () {
    fn into_outcome(self) -> Result<(), String> {
        Ok(())
    }
}

impl<T, E: std::fmt::Display> ClosingOutcome for Result<T, E> {
    fn into_outcome(self) -> Result<(), String> {
        self.map(|_| ()).map_err(|err| err.to_string())
    }
}

/// The closing saves' two helpers (`saved` and `saveStores` of the original's before-quit handler).
#[derive(Clone)]
struct ClosingSaves {
    diag: Arc<DiagLog>,
    log: Logger,
    stores: Arc<Mutex<SavedStores>>,
}

impl ClosingSaves {
    /// Each closing step is bounded: one that fails or never settles (a write that hangs) is traced and logged,
    /// and neither keeps the other saves from being awaited nor PlayOut from quitting.
    // PORT-NOTE: `bounded()` of store/bounded is inlined: the task runs as a task of its own, so one that ran out
    // of time keeps running (as a promise does) instead of being dropped with the timeout.
    async fn saved<F>(&self, name: &str, task: F, ms: u64)
    where
        F: Future + Send + 'static,
        F::Output: ClosingOutcome + Send + 'static,
    {
        // A step that panics is traced like one that failed; it must not end PlayOut before the other saves.
        let running = tokio::spawn(async move {
            match catch_panic_async(task).await {
                Ok(outcome) => outcome.into_outcome(),
                Err(panic) => Err(panic_text(&*panic)),
            }
        });
        let why = match tokio::time::timeout(Duration::from_millis(ms), running).await {
            Ok(Ok(Ok(()))) => {
                self.diag.line(&format!("closing: {name} saved"));
                return;
            }
            Ok(Ok(Err(message))) => format!("failed: {message}"),
            Ok(Err(join)) => format!("failed: {join}"),
            Err(_) => format!("timed out after {} s", ms as f64 / 1000.0),
        };
        self.diag.line(&format!("closing: {name} {why}"));
        self.log.error(&format!("closing: {name} {why}"));
    }

    /// A store file whose write failed is traced as failed, not as saved (`try_flush` resolves false, never fails).
    async fn save_stores(&self, pass: &str) {
        let stores: Vec<(String, Arc<dyn FlushableStore>)> = self
            .stores
            .lock()
            .iter()
            .map(|(name, store)| (name.clone(), store.clone()))
            .collect();
        join_all(stores.into_iter().map(|(name, store)| {
            let name = format!("{name}{pass}");
            async move {
                self.saved(
                    &name,
                    async move {
                        if store.try_flush().await {
                            Ok(())
                        } else {
                            Err("the file could not be written")
                        }
                    },
                    CLOSE_SAVE_TIMEOUT_MS,
                )
                .await;
            }
        }))
        .await;
    }
}

/// The paired hosts' games, as the achievements scan (`RemoteGamesSource`) and the Steam tags (`SteamTagsRemote`)
/// read them.
struct RemoteGames {
    streaming: Arc<StreamingService>,
}

#[async_trait]
impl RemoteGamesSource for RemoteGames {
    async fn games(&self) -> anyhow::Result<Vec<Game>> {
        Ok(self.streaming.remote_library().await.games)
    }

    async fn paired_hosts(&self) -> Option<anyhow::Result<i64>> {
        Some(Ok(self.streaming.status().await.client.hosts.len() as i64))
    }

    fn changed(&self) {
        self.streaming.note_remote_achievements();
    }
}

#[async_trait]
impl SteamTagsRemote for RemoteGames {
    async fn game(&self, game_id: &str) -> Option<Game> {
        self.streaming
            .remote_library()
            .await
            .games
            .into_iter()
            .find(|g| g.id == game_id)
    }

    fn changed(&self) {
        self.streaming.note_remote_achievements();
    }
}

/// Diagnostics and tests (`PLAYOUT_STREAMING_NO_UPNP=1`): never ask the router to forward ports.
struct NoUpnp;

#[async_trait]
impl UpnpClient for NoUpnp {
    async fn discover(&self, _timeout_ms: Option<u64>) -> Option<UpnpGateway> {
        None
    }
}

/// How long `--scan` waits for the cover lane after the scan before writing the report anyway.
const SCAN_REPORT_COVER_WAIT_MS: u64 = 10 * 60 * 1000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanReportSourceGames {
    installed: i64,
    total: i64,
    sample: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanReportCovers {
    total: i64,
    by_source: IndexMap<String, i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanReportSource {
    id: SourceId,
    enabled: bool,
    client: Value,
    game_count: i64,
    error: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanReport {
    user_data: String,
    duration_ms: i64,
    scan_ms: i64,
    cover_lane_ms: i64,
    covers: ScanReportCovers,
    added: i64,
    updated: i64,
    removed: i64,
    unknown_folders: Vec<String>,
    sources: Vec<ScanReportSource>,
    games: IndexMap<String, ScanReportSourceGames>,
}

/// Nothing is left for the cover lane to look at.
fn cover_lane_drained(p: &MetadataProgress) -> bool {
    p.cover_lane.unwrap_or(0) == 0 || p.queued == Some(0)
}

/// `--scan=<file>`: a support/diagnostic run that scans every enabled source and records what each one found. The
/// covers the scan queued are part of that: the report waits (at most SCAN_REPORT_COVER_WAIT_MS) until the cover
/// lane drains and records the covers per source (local caches, store CDNs, SteamGridDB), never for the full lane.
async fn write_scan_report(
    host: &Arc<dyn Host>,
    scan: &Arc<ScanService>,
    library: &Arc<LibraryService>,
    events: &Arc<EventBus>,
    target: &Path,
    log: &Logger,
) -> anyhow::Result<()> {
    let started_at = now_ms();
    let latest: Arc<Mutex<Option<MetadataProgress>>> = Arc::new(Mutex::new(None));
    let drained = Arc::new(tokio::sync::Notify::new());
    let off = events.on(
        PlayOutEventName::MetadataProgress,
        cl!(latest, drained => move |event: &PlayOutEvent| {
            if let PlayOutEvent::MetadataProgress(p) = event {
                *latest.lock() = Some(p.clone());
                if cover_lane_drained(p) {
                    drained.notify_one();
                }
            }
        }),
    );
    let result = scan.run(None::<Vec<SourceId>>, None).await?;
    let scan_ms = now_ms() - started_at;
    // `enqueue` emits its first progress inside `scan.run`, so `latest` tells whether a cover lane is running.
    let cover_start = now_ms();
    let pending = latest.lock().clone();
    if pending
        .as_ref()
        .is_some_and(|p| p.cover_lane.unwrap_or(0) > 0)
    {
        // `notify_one` keeps a permit from any drained progress during the scan (between two sources, say), so the
        // newest progress decides whether the lane is done. That also ends the wait for a lane that drained just
        // before it started.
        let _ = tokio::time::timeout(Duration::from_millis(SCAN_REPORT_COVER_WAIT_MS), async {
            while !latest.lock().as_ref().is_some_and(cover_lane_drained) {
                drained.notified().await;
            }
        })
        .await;
    }
    off();
    let cover_lane_ms = if pending.is_some() {
        now_ms() - cover_start
    } else {
        0
    };
    let games = library.games();
    let mut by_source: IndexMap<String, ScanReportSourceGames> = IndexMap::new();
    let mut covers = ScanReportCovers {
        total: 0,
        by_source: IndexMap::new(),
    };
    for game in &games {
        let row =
            by_source
                .entry(game.source.to_string())
                .or_insert_with(|| ScanReportSourceGames {
                    installed: 0,
                    total: 0,
                    sample: Vec::new(),
                });
        row.total += 1;
        if game.installed {
            row.installed += 1;
        }
        if row.sample.len() < 5 {
            row.sample
                .push(format!("{} [{}]", game.title, game.platform_id));
        }
        if game.media.cover.as_ref().is_some_and(|c| !c.is_empty()) {
            covers.total += 1;
            let source = game
                .metadata
                .sources
                .as_ref()
                .and_then(|sources| sources.get("art:cover").cloned())
                .unwrap_or_else(|| "unknown".to_string());
            *covers.by_source.entry(source).or_insert(0) += 1;
        }
    }
    let report = ScanReport {
        user_data: text(&host.path(PathName::UserData)),
        duration_ms: now_ms() - started_at,
        scan_ms,
        cover_lane_ms,
        covers,
        added: result.added as i64,
        updated: result.updated as i64,
        removed: result.removed as i64,
        unknown_folders: result.unknown_folders.clone().unwrap_or_default(),
        sources: result
            .sources
            .iter()
            .map(|s| ScanReportSource {
                id: s.id,
                enabled: s.enabled,
                client: serde_json::to_value(&s.client).unwrap_or(Value::Null),
                game_count: s.game_count as i64,
                error: s.error.clone(),
            })
            .collect(),
        games: by_source,
    };
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(target, serde_json::to_string_pretty(&report)?).await?;
    let covers_by_source = report
        .covers
        .by_source
        .iter()
        .map(|(s, n)| format!("{s} {n}"))
        .collect::<Vec<String>>()
        .join(", ");
    log.info(&format!(
        "scan report written to {} {} scan {scan_ms} ms, cover lane {cover_lane_ms} ms, covers {} [{}]",
        target.display(),
        report
            .sources
            .iter()
            .map(|s| format!("{}={}", s.id, s.game_count))
            .collect::<Vec<String>>()
            .join(" "),
        report.covers.total,
        if covers_by_source.is_empty() {
            "none"
        } else {
            covers_by_source.as_str()
        },
    ));
    Ok(())
}

/// The page's picture once it stopped changing: two alike, one after the other.
///
/// PORT-NOTE: the original took one picture after the fixed wait of `take_screenshot`. In a new profile WebView2 can
/// compile its shaders for seconds, in which the page gets no animation frame: that one picture showed the Library
/// half-way through its opening scroll, with no cards. A picture asked for meanwhile is slow to come and says nothing
/// about the page being at rest. A page that never rests (an install's progress) is taken as it is after
/// `SETTLE_LIMIT`.
async fn capture_settled(win: &BrowserWindow) -> anyhow::Result<Bitmap> {
    const SETTLE_STEP: Duration = Duration::from_millis(750);
    const SETTLE_LIMIT: Duration = Duration::from_secs(8);
    const SLOW_PICTURE: Duration = Duration::from_millis(1200);
    let started = tokio::time::Instant::now();
    let mut last: Option<Bitmap> = None;
    loop {
        let asked = tokio::time::Instant::now();
        let image = win.capture_page().await?;
        let slow = asked.elapsed() > SLOW_PICTURE;
        if last.as_ref() == Some(&image) || started.elapsed() >= SETTLE_LIMIT {
            return Ok(image);
        }
        last = (!slow).then_some(image);
        tokio::time::sleep(SETTLE_STEP).await;
    }
}

async fn take_screenshot(win: Option<BrowserWindow>, target: &Path) -> anyhow::Result<()> {
    let Some(win) = win else {
        return Ok(());
    };
    let log = create_logger("main");
    let (wanted_width, wanted_height) = (1920, 1080);
    // Windows clamps a window to the work area; insist on the content size once the window is shown.
    win.set_content_size(wanted_width, wanted_height);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let content = win.content_size();
    if content.width != wanted_width || content.height != wanted_height {
        log.warn(&format!(
            "screenshot window is {}x{} instead of {wanted_width}x{wanted_height} (display too small?)",
            content.width, content.height
        ));
    }
    let mut image = capture_settled(&win).await?;
    let size = image.size();
    if size.width != wanted_width || size.height != wanted_height {
        log.warn(&format!(
            "captured {}x{}; cropping to {wanted_width}x{wanted_height}",
            size.width, size.height
        ));
        image = image.crop(Bounds {
            x: 0,
            y: 0,
            width: size.width.min(wanted_width),
            height: size.height.min(wanted_height),
        });
    }
    if let Some(parent) = target.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    tokio::fs::write(target, image.to_png()).await?;
    log.info(&format!(
        "screenshot written to {} ({}x{})",
        target.display(),
        image.size().width,
        image.size().height
    ));
    Ok(())
}

/// The tray icon of [`create_app_tray`]: destroying it stops following the language and the icon's events.
struct AppTray {
    host: Arc<dyn Host>,
    tray: TrayId,
    destroyed: Arc<AtomicBool>,
    stop_following: Mutex<Option<Unsubscribe>>,
    stop_events: Mutex<Option<Unsubscribe>>,
}

impl TrayIcon for AppTray {
    fn destroy(&self) -> anyhow::Result<()> {
        if self.destroyed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(stop) = self.stop_following.lock().take() {
            stop();
        }
        if let Some(stop) = self.stop_events.lock().take() {
            stop();
        }
        self.host.destroy_tray(self.tray);
        Ok(())
    }
}

/// The system tray icon of Minimize to tray: the app icon, a click opens the window, the menu opens or quits.
fn create_app_tray(
    host: &Arc<dyn Host>,
    actions: TrayActions,
) -> anyhow::Result<Box<dyn TrayIcon>> {
    let icon = host.app_path().join("resources").join("icon.png");
    if !icon.is_file() {
        return Err(anyhow!("the app icon could not be read"));
    }
    let menu = || {
        vec![
            TrayMenuItem::item("open", &t_main("mainApp.tray.open", None)),
            TrayMenuItem::Separator,
            TrayMenuItem::item("quit", &t_main("mainApp.tray.quit", None)),
        ]
    };
    // 16 px at 100 % scaling, sharper sizes for 150 % and 200 %: the host scales the picture itself.
    let tray = host.create_tray(TrayOptions {
        icon,
        tooltip: "PlayOut".to_string(),
        menu: menu(),
    })?;
    let destroyed = Arc::new(AtomicBool::new(false));
    // The menu is built once: a change of Settings > System > Language builds it again in the new language.
    let stop_following = on_main_language_change(cl!(host, destroyed => move |_language: &str| {
        if !destroyed.load(Ordering::SeqCst) {
            host.set_tray_menu(tray, menu());
        }
    }));
    let stop_events = host
        .state()
        .subscribe(Arc::new(move |event: &HostEvent| match event {
            HostEvent::TrayClick { tray: clicked } if *clicked == tray => (actions.open)(),
            HostEvent::TrayMenuClick { tray: clicked, id } if *clicked == tray => {
                match id.as_str() {
                    "open" => (actions.open)(),
                    "quit" => (actions.quit)(),
                    _ => {}
                }
            }
            _ => {}
        }));
    Ok(Box::new(AppTray {
        host: host.clone(),
        tray,
        destroyed,
        stop_following: Mutex::new(Some(stop_following)),
        stop_events: Mutex::new(Some(stop_events)),
    }))
}

/// Best-effort: show the Windows touch keyboard (TabTip) for text entry on touch devices.
async fn show_touch_keyboard() {
    let candidates = [
        PathBuf::from(
            std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".to_string()),
        )
        .join("Common Files")
        .join("microsoft shared")
        .join("ink")
        .join("TabTip.exe"),
        PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()))
            .join("System32")
            .join("osk.exe"),
    ];
    for exe in candidates {
        if !path_exists(&exe).await {
            continue;
        }
        // A failed start is not an error here: the next candidate is tried.
        let mut command = std::process::Command::new(&exe);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // DETACHED_PROCESS: the keyboard outlives PlayOut and has no console of its own.
            command.creation_flags(0x0000_0008);
        }
        if command.spawn().is_ok() {
            return;
        }
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    fn cli(args: &[&str]) -> CliOptions {
        parse_cli(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn reads_the_mock_states_switch() {
        let options = cli(&["--mock", "--mock-query=overlay=1&queue=1"]);
        assert!(options.mock);
        assert_eq!(options.mock_query.as_deref(), Some("overlay=1&queue=1"));
        assert_eq!(cli(&["--mock-query="]).mock_query, None);
        assert_eq!(cli(&["--mock"]).mock_query, None);
    }
}
