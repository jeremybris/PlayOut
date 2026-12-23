// Recompilations (ARCHITECTURE.md §4.14): the service behind the UP button, the Recompilation page and Settings ›
// Recompilations. It owns the catalog (decomp-buddy + RecompLauncher, loaded ~20 s after start and then daily),
// matches it to the library (Game.metadata.recomp), runs installs and updates one at a time, checks installed
// recompilations for updates at start (then updates the ones set to update automatically), and launches a
// recompilation as a play session of the library game: game files placed or passed first, saves copied to and from
// <Emulation folder>/Recompilations Saves before and after, save folders searched for after install and detected
// around the first play when nobody knows them.
//
// PORT-NOTE: the TypeScript service was one closure (`createRecompService`) of ~4000 lines whose inner functions
// shared its local variables. Here the shared variables are the fields of `Inner` (the ones that change sit behind
// one lock, `Inner::m`, never held across an `.await`), and the inner functions are methods of `Inner`, spread over
// the private submodules below (recomp/service/*.rs) by the original file's own sections. The public face is
// `RecompService`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use anyhow::anyhow;
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::api::{
    AddRecompResult, RecompAnswerResult, RecompFolderKind, RecompImageOfferAnswer,
    SaveConflictKeep, Unsubscribe,
};
use playout_shared::recomp::{
    AddedRecomp, AddedRecompState, CloudRecomp, GameFileState, GameRecomps, InstalledRecomp,
    RecompAddInput, RecompBrowseView, RecompCatalogStatus, RecompCloudState, RecompEntry,
    RecompExeChosen, RecompExecutables, RecompHeldAnswer, RecompHeldImage, RecompHost,
    RecompImageOffer, RecompImportRequest, RecompImportResult, RecompImportScan,
    RecompLaunchFailure, RecompLaunchResult, RecompProgress, RecompProgressPhase, RecompRelease,
    RecompRepoCheck, RecompRepoCheckOk, RecompRowRelease, RecompSaves, RecompSendResult,
    RecompSettingsView,
};
use playout_shared::types::{
    Game, GameMetadata, GameRecompInfo, PlayOutEvent, RecompChangedPayload,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::emulation::emulation_dir::default_emulation_dir;
use crate::emulator_setup::types::Runner;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::launcher::SpawnError;
use crate::launcher::process_monitor::ProcessInfo;
use crate::launcher::types::{ChildProcess, LauncherService};
use crate::logger::Logger;
use crate::save_copy::shared::{create_keyed_lock, machine_id_of, KeyedLock};
use crate::services::library_service::{
    ApplyMetadataOptions, ApplyMetadataUpdate, ClearMetadataFieldOptions, LibraryService,
};
use crate::util::paths::{
    known_folders as real_known_folders, normalize_path, resolve, KnownFolders,
};

use super::achievements::RecompAchievementSource;
use super::assets::{is_installer_name, AssetHint};
use super::catalog::{LoadCatalogDeps, RecompCatalog};
use super::cloud::NowFn;
use super::executables::{exe_full_path, is_user_exe};
use super::game_folder::{ExtractImage, UnpackedGameSetup, UNPACKED_GAME_SETUPS};
use super::gamefiles::{DeveloperProfile, DigestCache};
use super::http_cache::{CachedFetchDeps, Fetch};
use super::import_run::RecompImporter;
use super::install::{InstallDeps, UninstallDeps};
use super::match_::TitleIndex;
use super::releases::GhRelease;
use super::saves::SaveContext;
use super::seen::SeenFile;
use super::state::{RecompManifest, RecompState};

pub use crate::services::held_files::HeldEntry;
pub use crate::services::local_delete::{HeldOutcome, HoldResult};

// The sections of the original file, one private submodule each (see the PORT-NOTE at the top).
mod catalog_match;
mod held;
mod images;
mod installs;
mod launch;
mod lifecycle;
mod methods;
mod saves_copy;
mod views;

// ---------------------------------------------------------------------------------------------------------------
// What the service is given
// ---------------------------------------------------------------------------------------------------------------

/// What `RecompCloudLink::submit_recomp` is given (TS: the inline `{ id, repo, game, systemId, blurb? }`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecompSubmitInput {
    pub id: String,
    pub repo: String,
    pub game: String,
    pub system_id: String,
    pub blurb: Option<String>,
}

/// Told how far a waiting recompilation got: (id, state, the pull request, why it was refused).
pub type RecompDeliveredListener =
    Arc<dyn Fn(&str, AddedRecompState, Option<&str>, Option<&str>) + Send + Sync>;

/// The metadata cloud as the browser's Add uses it (MetadataCloudService): PlayOut's own list of recompilations, and
/// sending one the user added (the owner publishes it, anyone else suggests it).
#[async_trait]
pub trait RecompCloudLink: Send + Sync {
    fn cloud_recomps(&self) -> Vec<CloudRecomp>;
    fn on_cloud_recomps(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Unsubscribe;
    async fn submit_recomp(&self, input: RecompSubmitInput) -> anyhow::Result<RecompSendResult>;
    fn withdraw_recomp(&self, id: &str);
    fn on_recomp_delivered(&self, listener: RecompDeliveredListener) -> Unsubscribe;
    /// Told when adds start being sent (Suggest my edits switched on, the owner's token works): the waiting ones
    /// go. `None`: this link never tells (TS: the method is optional).
    fn on_sending_recomps(&self, _listener: Arc<dyn Fn() + Send + Sync>) -> Option<Unsubscribe> {
        None
    }
    /// Whether an add is sent at all (the owner, or Suggest my edits on).
    fn sends_recomps(&self) -> bool;
    /// Ids of the recompilations waiting in its queue.
    fn queued_recomp_ids(&self) -> Vec<String>;
}

#[async_trait]
impl RecompCloudLink for crate::metadata_cloud::service::MetadataCloudService {
    fn cloud_recomps(&self) -> Vec<CloudRecomp> {
        crate::metadata_cloud::service::MetadataCloudService::cloud_recomps(self)
    }

    fn on_cloud_recomps(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Unsubscribe {
        crate::metadata_cloud::service::MetadataCloudService::on_cloud_recomps(self, move || {
            listener()
        })
    }

    async fn submit_recomp(&self, input: RecompSubmitInput) -> anyhow::Result<RecompSendResult> {
        let options = crate::metadata_cloud::service::SubmitRecompOptions {
            id: input.id,
            repo: input.repo,
            game: input.game,
            system_id: input.system_id,
            blurb: input.blurb,
        };
        let sending =
            crate::metadata_cloud::service::MetadataCloudService::submit_recomp(self, options);
        Ok(sending.await)
    }

    fn withdraw_recomp(&self, id: &str) {
        crate::metadata_cloud::service::MetadataCloudService::withdraw_recomp(self, id)
    }

    fn on_recomp_delivered(&self, listener: RecompDeliveredListener) -> Unsubscribe {
        crate::metadata_cloud::service::MetadataCloudService::on_recomp_delivered(
            self,
            move |id: &str,
                  state: AddedRecompState,
                  pr_url: Option<&str>,
                  refused: Option<&str>| { listener(id, state, pr_url, refused) },
        )
    }

    fn on_sending_recomps(&self, listener: Arc<dyn Fn() + Send + Sync>) -> Option<Unsubscribe> {
        Some(
            crate::metadata_cloud::service::MetadataCloudService::on_sending_recomps(
                self,
                move || listener(),
            ),
        )
    }

    fn sends_recomps(&self) -> bool {
        crate::metadata_cloud::service::MetadataCloudService::sends_recomps(self)
    }

    fn queued_recomp_ids(&self) -> Vec<String> {
        crate::metadata_cloud::service::MetadataCloudService::queued_recomp_ids(self)
    }
}

/// What the service needs of the library (LibraryService, or a fake in tests).
///
/// PORT-NOTE: TS picked `games | getGame | applyMetadata | clearMetadataField` of LibraryService, and only ever
/// called the last two for `metadata.recomp` with `{ overwrite: true, quiet: true }` / `{ quiet: true }`. The seam
/// says just that, so a test's fake needs no part of the library's general metadata machinery.
pub trait RecompLibrary: Send + Sync {
    fn games(&self) -> Vec<Game>;
    fn get_game(&self, id: &str) -> Option<Game>;
    /// `applyMetadata(id, { metadata: { recomp: info } }, { overwrite: true, quiet: true })`.
    fn apply_recomp_info(&self, id: &str, info: GameRecompInfo);
    /// `clearMetadataField(id, 'recomp', { quiet: true })`: whether the game had the field.
    fn clear_recomp_info(&self, id: &str) -> bool;
}

impl RecompLibrary for LibraryService {
    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn apply_recomp_info(&self, id: &str, info: GameRecompInfo) {
        // A game that left the library meanwhile has nothing to write to.
        let _ = LibraryService::apply_metadata(
            self,
            id,
            ApplyMetadataUpdate {
                metadata: Some(GameMetadata {
                    recomp: Some(info),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ApplyMetadataOptions {
                overwrite: Some(true),
                quiet: Some(true),
                ..Default::default()
            },
        );
    }

    fn clear_recomp_info(&self, id: &str) -> bool {
        LibraryService::clear_metadata_field(
            self,
            id,
            "recomp",
            ClearMetadataFieldOptions { quiet: Some(true) },
        )
    }
}

/// One file-type filter of a file picker (`{ name, extensions }`).
pub type ChooseFileFilter = crate::host::FileFilter;

/// `RecompDialogs::choose_file`'s options.
#[derive(Debug, Clone, Default)]
pub struct ChooseFileOptions {
    pub title: String,
    pub filters: Option<Vec<ChooseFileFilter>>,
    /// The folder (or file) the picker opens on.
    pub default_path: Option<String>,
}

#[async_trait]
pub trait RecompDialogs: Send + Sync {
    async fn choose_file(&self, options: ChooseFileOptions) -> Option<PathBuf>;
    async fn choose_folder(&self, title: &str) -> Option<PathBuf>;
    /// Several folders at once (Import). Empty = cancelled.
    ///
    /// PORT-NOTE: optional in TS (absent: one folder through chooseFolder); the default body is that fallback.
    async fn choose_folders(&self, title: &str) -> Vec<PathBuf> {
        self.choose_folder(title).await.into_iter().collect()
    }
}

/// What starting a process needs here (the parts of Node's `SpawnOptions` the service sets: always detached, with
/// its streams going nowhere).
///
/// PORT-NOTE: `env` holds only the variables added to PlayOut's own environment (TS passed the merged
/// `{ ...process.env, ...extra }`; the child inherits PlayOut's environment either way).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecompSpawnOptions {
    pub cwd: PathBuf,
    pub env: IndexMap<String, String>,
    /// The arguments are already one quoted command line (the cmd.exe wrapper): pass them through untouched.
    pub windows_verbatim_arguments: bool,
}

/// `spawn(file, args, options)`.
///
/// PORT-NOTE: answers at once with the child or the error (Node reported both later, through the child's `'spawn'`
/// and `'error'` events), as the launcher's `LaunchIo::spawn` does.
pub type SpawnFn = Arc<
    dyn Fn(&str, &[String], &RecompSpawnOptions) -> Result<ChildProcess, SpawnError> + Send + Sync,
>;

/// `OriginalImageFiles::plan`'s and `trash`'s options. `recomp_running`: the game "running" now is this
/// recompilation (it does not read the image), not an emulator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImagePlanOptions {
    pub recomp_running: bool,
}

/// What would go to the Recycle Bin, or why it cannot now (`{ paths, totalBytes } | { refusal }`).
#[derive(Debug, Clone, PartialEq)]
pub enum ImagePlan {
    Plan {
        paths: Vec<String>,
        total_bytes: Option<u64>,
    },
    Refusal {
        refusal: String,
    },
}

/// `{ ok, message }`: what moving files to the Recycle Bin did.
pub type ImageActionResult = RecompAnswerResult;

/// An unpacked game folder's size, or why the folder guards refuse it (`{ totalBytes } | { refusal }`).
#[derive(Debug, Clone, PartialEq)]
pub enum UnpackedFolderPlan {
    Plan { total_bytes: Option<u64> },
    Refusal { refusal: String },
}

/// Records the entries about to be moved aside, before anything moves.
pub type BeforeMove =
    Arc<dyn Fn(Vec<HeldEntry>) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// `OriginalImageFiles::hold`'s options.
#[derive(Clone)]
pub struct HoldImageOptions {
    pub recomp_running: bool,
    pub before_move: BeforeMove,
}

/// `OriginalImageFiles::hold_folder`'s options.
#[derive(Clone)]
pub struct HoldFolderOptions {
    pub before_move: BeforeMove,
}

/// The game whose disc image is restored (`{ gameId, image }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreCard {
    pub game_id: String,
    pub image: String,
}

/// A library ROM game's disc image on disk (services/local_delete.rs does the file work, with its guards): what
/// would go to the Recycle Bin, and moving it there for a recompilation (the card stays: Game.rom_removed).
///
/// PORT-NOTE: `folderPlan`, `trashFolder`, `hold`, `holdFolder`, `release` and `restore` were optional members in
/// TS and the service asked whether they were there. Here every method exists and the three `supports_*` answers
/// say what the object can really do (all true by default, as the real one can); the default bodies only fail.
#[async_trait]
pub trait OriginalImageFiles: Send + Sync {
    async fn plan(&self, game_id: &str, options: ImagePlanOptions) -> anyhow::Result<ImagePlan>;
    async fn trash(
        &self,
        game_id: &str,
        recomp_id: &str,
        options: ImagePlanOptions,
    ) -> anyhow::Result<ImageActionResult>;

    /// `folder_plan` and `trash_folder` are there. False: an unpacked game folder is never offered.
    fn supports_folders(&self) -> bool {
        true
    }
    /// `hold`, `release` and `restore` are there (the test run after Delete). False: a Delete answer moves the
    /// files to the Recycle Bin at once, untested.
    fn supports_hold(&self) -> bool {
        true
    }
    /// `hold_folder` is there.
    fn supports_hold_folder(&self) -> bool {
        true
    }

    /// A game folder PlayOut unpacked for a setup program ("Delete the unpacked game folder"): its size, or why the
    /// folder guards refuse it.
    async fn folder_plan(&self, _dir: &Path) -> anyhow::Result<UnpackedFolderPlan> {
        Err(anyhow!("unpacked game folders cannot be deleted here"))
    }
    /// Move that folder to the Recycle Bin (never deleted for good).
    async fn trash_folder(&self, _dir: &Path) -> anyhow::Result<ImageActionResult> {
        Err(anyhow!("unpacked game folders cannot be deleted here"))
    }
    /// The test run after Delete (services/held_files.rs): a Delete answer moves the image aside, records it first
    /// through `before_move`, and keeps the card; the recompilation is then started, and the files go to the Recycle
    /// Bin (release) once it runs, or back (restore).
    async fn hold(
        &self,
        _game_id: &str,
        _recomp_id: &str,
        _hold_id: &str,
        _options: HoldImageOptions,
    ) -> anyhow::Result<HoldResult> {
        Err(anyhow!("files cannot be moved aside here"))
    }
    async fn hold_folder(
        &self,
        _dir: &Path,
        _hold_id: &str,
        _options: HoldFolderOptions,
    ) -> anyhow::Result<HoldResult> {
        Err(anyhow!("folders cannot be moved aside here"))
    }
    async fn release(&self, _entries: &[HeldEntry], _hold_id: &str) -> anyhow::Result<HeldOutcome> {
        Err(anyhow!("files cannot be moved aside here"))
    }
    async fn restore(
        &self,
        _entries: &[HeldEntry],
        _hold_id: &str,
        _card: Option<RestoreCard>,
    ) -> anyhow::Result<HeldOutcome> {
        Err(anyhow!("files cannot be moved aside here"))
    }
}

/// The art of a card (`{ cover, hero, icon }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecompGamesArt {
    pub cover: Option<String>,
    pub hero: Option<String>,
    pub icon: Option<String>,
}

/// `RecompGames::add`'s input.
#[derive(Debug, Clone, PartialEq)]
pub struct RecompGamesAddInput {
    pub title_key: String,
    pub title: String,
    pub platform_id: String,
    pub recomp: GameRecompInfo,
    pub art: RecompGamesArt,
}

/// `RecompGames::add_entry`'s input.
#[derive(Debug, Clone, PartialEq)]
pub struct RecompGamesAddEntryInput {
    pub recomp_id: String,
    pub title: String,
    pub platform_id: String,
    pub recomp: GameRecompInfo,
    pub favorite: bool,
    pub description: String,
    pub developer: String,
    pub art: RecompGamesArt,
}

/// Library cards that are a recompilation alone (shared recomp_play recomp_only_key): made when a recompilation is
/// installed and its original game is not in the library, gone once none of the game's recompilations is installed.
pub trait RecompGames: Send + Sync {
    /// Add the card (with art from the recompilation's catalog entries); None when it was there already.
    fn add(&self, input: RecompGamesAddInput) -> Option<String>;
    /// Take the card out of the library (its cached art too).
    fn remove(&self, game_id: &str);
    /// The original game is in the library now: the card's play history moves to it and the card goes.
    fn absorb(&self, from_id: &str, into_id: &str);
    /// `add_entry` is there (TS: an optional member). False: the browser's Add to library is refused.
    fn supports_add_entry(&self) -> bool {
        true
    }
    /// Add a recompilation's own card (the browser's Add to library), not installed, whatever else is in the
    /// library; the card's id (also when it was there already).
    fn add_entry(&self, input: RecompGamesAddEntryInput) -> String;
    /// Set a card's favourite (a recompilation favourited in the browser). Optional in TS: by default nothing.
    fn set_favorite(&self, _game_id: &str, _favorite: bool) {}
}

/// `loadCatalog(deps)`.
pub type LoadCatalogFn =
    Arc<dyn Fn(LoadCatalogDeps) -> BoxFuture<'static, anyhow::Result<RecompCatalog>> + Send + Sync>;
/// `fetchReleases(entry, deps, { force })`.
pub type FetchReleasesFn = Arc<
    dyn Fn(RecompEntry, CachedFetchDeps, bool) -> BoxFuture<'static, anyhow::Result<Vec<GhRelease>>>
        + Send
        + Sync,
>;
/// `fetchReadme(entry, deps)`.
pub type FetchReadmeFn = Arc<
    dyn Fn(RecompEntry, CachedFetchDeps) -> BoxFuture<'static, anyhow::Result<String>>
        + Send
        + Sync,
>;
/// `installRecomp(entry, release, previous, deps)`.
pub type InstallFn = Arc<
    dyn Fn(
            RecompEntry,
            GhRelease,
            Option<InstalledRecomp>,
            InstallDeps,
        ) -> BoxFuture<'static, anyhow::Result<InstalledRecomp>>
        + Send
        + Sync,
>;
/// `uninstallRecomp(installed, deps)`.
pub type UninstallFn = Arc<
    dyn Fn(InstalledRecomp, UninstallDeps) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync,
>;
/// A path handed to the shell (`openPath`, `trash`).
pub type PathActionFn = Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

pub struct RecompServiceDeps {
    pub user_data: PathBuf,
    /// The folder PlayOut.exe is in (installs go to <exeDir>/Recompilations when it is writable).
    pub exe_dir: PathBuf,
    pub library: Arc<dyn RecompLibrary>,
    /// `track` and `running` of the launcher.
    pub launcher: Arc<dyn LauncherService>,
    pub events: Arc<EventBus>,
    pub dialog: Arc<dyn RecompDialogs>,
    /// Open a folder in Explorer (fails with the shell's message).
    pub open_path: PathActionFn,
    /// A play session of a recompilation ended (after its saves were handled): its achievements are read again.
    pub after_played: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    /// The disc images behind the "Delete the original disc image?" question (image_offer.rs); absent = never asked.
    pub original_image: Option<Arc<dyn OriginalImageFiles>>,
    /// Library cards for installed recompilations whose game is not in the library; absent = none are made.
    pub recomp_games: Option<Arc<dyn RecompGames>>,
    /// The metadata cloud (PlayOut's list of recompilations, sending the ones added here); absent = local only.
    pub cloud: Option<Arc<dyn RecompCloudLink>>,
    /// Move a folder to the Recycle Bin (Remove an added recompilation and uninstall it); absent = deleted.
    pub trash: Option<PathActionFn>,
    /// The clipboard's text (the Add dialog's Paste).
    pub clipboard_text: Option<Arc<dyn Fn() -> BoxFuture<'static, String> + Send + Sync>>,
    pub log: Logger,
    /// Every running process with its program's path (the launcher's process monitor): Import refuses a folder a
    /// running program was started from, and while the other launcher is open. Absent: not checked.
    pub processes:
        Option<Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Vec<ProcessInfo>>> + Send + Sync>>,
    /// The user's Documents folder (it may be redirected to OneDrive).
    pub documents: Option<PathBuf>,
    /// The Emulation folder in use (Settings › Library; default <userData>/Emulation): save copies live in its
    /// "Recompilations Saves" folder.
    pub emulation_dir: Option<Arc<dyn Fn() -> PathBuf + Send + Sync>>,
    // --- seams (tests) ---
    /// The Recompilations folder (default: resolve_recomp_root).
    pub root: Option<PathBuf>,
    pub fetch: Option<Fetch>,
    pub load_catalog: Option<LoadCatalogFn>,
    pub fetch_releases: Option<FetchReleasesFn>,
    pub fetch_readme: Option<FetchReadmeFn>,
    pub install: Option<InstallFn>,
    pub uninstall: Option<UninstallFn>,
    pub run: Option<Runner>,
    pub spawn: Option<SpawnFn>,
    pub known_folders: Option<Arc<dyn Fn() -> KnownFolders + Send + Sync>>,
    /// This PC's name in the save copies (default: the computer name).
    pub machine: Option<String>,
    /// This install's own id in the save copies (default: save_copy/shared.rs machine_id_of(user_data)).
    pub machine_id: Option<String>,
    pub now: Option<NowFn>,
    /// Whether this PC is online (Electron's net.isOnline). At start the catalogs are checked for new recompilations
    /// when online; offline, they are checked again every `online_retry_ms` until a check reaches every catalog.
    pub is_online: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Catalog load after start (default 10 s) and then every `refresh_every_ms` (default a day).
    pub start_delay_ms: Option<u64>,
    pub refresh_every_ms: Option<u64>,
    /// While the start-up check has not reached every catalog, it is tried again this often (default 2 min).
    pub online_retry_ms: Option<u64>,
    /// How often the end of a recompilation's play session is checked after its process exits (default 3 s).
    pub session_poll_ms: Option<u64>,
    /// Library changes are matched this long after the last one (default 1.5 s).
    pub match_debounce_ms: Option<u64>,
    /// The test run after Delete: the recompilation's play session must last at least this long and end with a
    /// normal exit (default IMAGE_TEST_MS); its end is checked every `image_test_poll_ms` (default 1 s).
    pub image_test_ms: Option<u64>,
    pub image_test_poll_ms: Option<u64>,
    /// PlayOut's Xbox image helper (resources\xbox\PlayOutXbox.exe): a setup program that takes the game unpacked
    /// (game_folder.rs) gets the player's disc image unpacked with it first.
    pub xbox_helper: Option<PathBuf>,
    /// Seams (tests): the user's home folder, the image unpacker and the table of such setup programs.
    pub homedir: Option<Arc<dyn Fn() -> PathBuf + Send + Sync>>,
    pub extract_xbox_image: Option<ExtractImage>,
    pub unpacked_game_setups: Option<Vec<UnpackedGameSetup>>,
}

pub(crate) const DAY_MS: u64 = 24 * 60 * 60 * 1000;
/// The test run after Delete: a recompilation that ran at least this long and then closed normally (exit code 0)
/// runs without its disc image (one that closed before, or with an error, did not: a crash, or it refused to run
/// without it). Still running proves nothing (it may wait on a "disc image not found" box): the verdict waits for
/// the game to close.
pub const IMAGE_TEST_MS: u64 = 20_000;
/// Game files bigger than this are not hashed on the page or at launch (an 8 GB disc would hold the start up).
pub(crate) const VERIFY_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
/// A play session is waited for at most this long before the after-play work runs anyway.
pub(crate) const SESSION_WAIT_MAX_MS: u64 = 12 * 60 * 60 * 1000;

// ---------------------------------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------------------------------

/// `err instanceof Error ? err.message : String(err)`.
pub(crate) fn message(err: &anyhow::Error) -> String {
    err.to_string()
}

/// A path as the records and the screens keep it.
pub(crate) fn text(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().into_owned()
}

/// `tMain(key)`.
pub(crate) fn tm(key: &str) -> String {
    t_main(key, None)
}

/// `new Error(tMain(key))`.
pub(crate) fn tm_err(key: &str) -> anyhow::Error {
    anyhow!(tm(key))
}

/// Node's `path.basename` (either separator ends a folder name).
pub(crate) fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    match trimmed.rfind(['\\', '/']) {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// Node's `path.dirname`.
pub(crate) fn dirname(path: &str) -> String {
    match Path::new(path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => text(parent),
        Some(_) => ".".to_string(),
        None => path.to_string(),
    }
}

/// Node's `path.extname` (a name that only starts with a dot has none).
pub(crate) fn extname(path: &str) -> String {
    let name = basename(path);
    match name.rfind('.') {
        Some(i) if i > 0 => name[i..].to_string(),
        _ => String::new(),
    }
}

/// `(await fs.stat(p).catch(() => null))?.isFile()`.
pub(crate) async fn is_file(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref())
        .await
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// `(await fs.stat(p).catch(() => null))?.isDirectory()`.
pub(crate) async fn is_dir(path: impl AsRef<Path>) -> bool {
    tokio::fs::metadata(path.as_ref())
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// `Date.toISOString()`.
pub(crate) fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Whether two tags name the same release ("v1.2" and "1.2" do).
pub(crate) fn same_tag(a: &str, b: &str) -> bool {
    fn n(t: &str) -> String {
        let lower = t.trim().to_lowercase();
        let mut chars = lower.chars();
        // `/^v(?=\d)/`
        if chars.next() == Some('v') && chars.next().is_some_and(|c| c.is_ascii_digit()) {
            lower[1..].to_string()
        } else {
            lower
        }
    }
    n(a) == n(b)
}

/// Host and repo of an entry id ("github:owner/repo#slug"), for an installed entry the catalog no longer lists.
pub fn stub_entry(id: &str, installed: Option<&InstalledRecomp>) -> RecompEntry {
    // `/^(github|gitlab|codeberg):([^#]+)/`
    let parsed = [
        ("github:", RecompHost::Github),
        ("gitlab:", RecompHost::Gitlab),
        ("codeberg:", RecompHost::Codeberg),
    ]
    .into_iter()
    .find_map(|(prefix, host)| {
        let rest = id.strip_prefix(prefix)?;
        let repo = rest.split('#').next().unwrap_or("");
        (!repo.is_empty()).then(|| (host, repo.to_string()))
    });
    let (host, repo) = parsed.unwrap_or((RecompHost::Github, id.to_string()));
    let base = match host {
        RecompHost::Github => "https://github.com",
        RecompHost::Gitlab => "https://gitlab.com",
        RecompHost::Codeberg => "https://codeberg.org",
    };
    let name = repo.split('/').next_back().unwrap_or(&repo).to_string();
    let exe = auto_exe_of(installed);
    RecompEntry {
        id: id.to_string(),
        name: name.clone(),
        game: name,
        system_id: "other".to_string(),
        console: String::new(),
        other_names: None,
        host,
        repo_url: format!("{base}/{repo}"),
        author: repo.split('/').next().unwrap_or("").to_string(),
        repo,
        blurb: String::new(),
        description: String::new(),
        features: Vec::new(),
        tags: Vec::new(),
        latest_tag: installed.map(|i| i.tag.clone()),
        released: None,
        added_at: None,
        updated_at: None,
        download_bytes: None,
        stars: None,
        downloads: None,
        license: None,
        completeness: None,
        recommended: false,
        asset_pattern: installed.map(|i| i.asset.clone()),
        installer: exe.as_deref().is_some_and(is_installer_name),
        exe,
        scanned_sha256: None,
        scanned_asset: None,
        needs: Vec::new(),
        setup_notes: Vec::new(),
        save_paths: Vec::new(),
        icon_url: None,
        cover_url: None,
        hero_url: None,
        archived: false,
        sources: Vec::new(),
        rl: None,
    }
}

/// An install another launcher made at a version PlayOut could not find among the project's releases (Import): the
/// update check offers the newest release, and an update installs it.
pub fn version_unknown(installed: &InstalledRecomp) -> bool {
    installed
        .imported
        .as_ref()
        .is_some_and(|imported| !imported.version_known)
}

/// PlayOut's own pick of the program of an install (not the one the user chose instead).
fn auto_exe_of(installed: Option<&InstalledRecomp>) -> Option<String> {
    let installed = installed?;
    if installed.exe_chosen == Some(RecompExeChosen::User) {
        installed.auto_exe.clone().flatten()
    } else {
        installed.exe.clone()
    }
}

/// The asset hint for an entry (and what is installed of it).
pub(crate) fn hint_of(entry: &RecompEntry, installed: Option<&InstalledRecomp>) -> AssetHint {
    AssetHint {
        pattern: entry.asset_pattern.clone(),
        previous_name: installed.map(|i| i.asset.clone()),
        previous_tag: installed.map(|i| i.tag.clone()),
        ..Default::default()
    }
}

/// Whether the installed program is the project's setup program (it is run, not tracked as play). A program the
/// user chose is the game (started and tracked as play), unless it is the very setup program PlayOut picked.
pub(crate) fn is_installer_record(entry: &RecompEntry, installed: &InstalledRecomp) -> bool {
    if is_user_exe(installed) {
        let auto = installed.auto_exe.clone().flatten();
        let Some(auto) = auto.filter(|a| !a.is_empty()) else {
            return false;
        };
        let chosen = installed.exe.clone().unwrap_or_default();
        let same = normalize_path(exe_full_path(installed, &chosen))
            == normalize_path(exe_full_path(installed, &auto));
        let mut as_auto = installed.clone();
        as_auto.exe = Some(auto);
        as_auto.exe_chosen = None;
        return same && is_installer_record(entry, &as_auto);
    }
    match installed.exe.as_deref().filter(|e| !e.is_empty()) {
        Some(exe) => {
            is_installer_name(exe) || (entry.installer && installed.release_files.len() <= 1)
        }
        None => false,
    }
}

/// A game as the catalog match reads it: a card whose disc image went to the Recycle Bin for its recompilation
/// (Game.rom_removed) is matched by its image's name as before, so it keeps its recompilation.
pub(crate) fn matchable(game: &Game) -> Game {
    match &game.rom_removed {
        Some(removed) if game.rom_path.as_deref().is_none_or(str::is_empty) => {
            let mut copy = game.clone();
            copy.rom_path = Some(removed.rom_path.clone());
            copy
        }
        _ => game.clone(),
    }
}

/// A job several callers wait for (a JS promise handed to each of them): it runs whether or not anyone waits.
pub(crate) type SharedJob<T> = Shared<BoxFuture<'static, Result<T, String>>>;

pub(crate) fn spawn_shared<T, F>(job: F) -> SharedJob<T>
where
    T: Clone + Send + Sync + 'static,
    F: std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
{
    let handle = crate::main_process::spawn_awaited(job);
    async move {
        match handle.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => Err(message(&err)),
            Err(err) => Err(err.to_string()),
        }
    }
    .boxed()
    .shared()
}

/// `void promise.catch(log)`: a task nobody waits for, which tells its own errors.
pub(crate) fn detach(task: impl std::future::Future<Output = ()> + Send + 'static) {
    let log = crate::logger::create_logger("recomp");
    tokio::spawn(crate::main_process::log_panic(log, task));
}

// --- the manifest (state.rs), as this service reads and changes it ---------------------------------------------------

/// `(await state.read())`.
pub(crate) async fn st_read(st: &Arc<dyn RecompState>) -> anyhow::Result<RecompManifest> {
    st.read().await
}

/// `state.update(fn)`: the manifest after the change, and what `change` answered. A failing `change` writes nothing.
pub(crate) async fn st_update_with<R, F>(
    st: &Arc<dyn RecompState>,
    change: F,
) -> anyhow::Result<(RecompManifest, R)>
where
    R: Send,
    F: FnOnce(&mut RecompManifest) -> anyhow::Result<R> + Send,
{
    let slot: Arc<Mutex<Option<R>>> = Arc::new(Mutex::new(None));
    let filled = slot.clone();
    let manifest = st
        .update(move |m: &mut RecompManifest| {
            let answer = change(m)?;
            *filled.lock() = Some(answer);
            Ok(())
        })
        .await?;
    let answer = slot.lock().take();
    match answer {
        Some(answer) => Ok((manifest, answer)),
        None => Err(anyhow!("the recompilations manifest was not changed")),
    }
}

/// `state.update(fn)` for a change that cannot fail.
pub(crate) async fn st_update<F>(
    st: &Arc<dyn RecompState>,
    change: F,
) -> anyhow::Result<RecompManifest>
where
    F: FnOnce(&mut RecompManifest) + Send,
{
    let (manifest, ()) = st_update_with(st, move |m| {
        change(m);
        Ok(())
    })
    .await?;
    Ok(manifest)
}

// ---------------------------------------------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------------------------------------------

/// What `state()` has done once (the save copies' migration, the check of the install folders).
#[derive(Default)]
struct StateInit {
    migrated: bool,
    dirs_checked: bool,
}

/// One install or update waiting its turn (`tag`: that release; None = the newest).
type QueuedInstall = (String, Option<String>);

/// The service's variables that change (TS: the closure's `let`s and collections).
#[derive(Default)]
pub(crate) struct Mut {
    /// The catalog in use: the loaded one (base_catalog) with PlayOut's list and this PC's adds laid in
    /// (with_extras). Whether the catalogs were loaded is always asked of base_catalog: the adds alone are not a
    /// loaded catalog.
    catalog: Option<Arc<RecompCatalog>>,
    /// The catalogs as loaded (decomp-buddy + RecompLauncher).
    base_catalog: Option<Arc<RecompCatalog>>,
    /// The recompilations added in the browser on this PC (recomp-added.json); read on first use.
    added: Vec<AddedRecomp>,
    /// The last successful Check of each repository (Add uses what it found).
    checks: HashMap<String, RecompRepoCheckOk>,
    index: Option<Arc<TitleIndex>>,
    /// Entry id -> the key of the title it is in.
    title_of_entry: Arc<HashMap<String, String>>,
    catalog_job: Option<(u64, SharedJob<Arc<RecompCatalog>>)>,
    job_seq: u64,
    /// The installed entries and preferred versions as the last library match read them (recomp_for_game).
    known_installed: Vec<String>,
    known_preferred: IndexMap<String, String>,
    refreshing: bool,
    /// Recompilations seen in complete catalog checks (the browser's "new" marks); read on first use.
    seen: Option<SeenFile>,
    /// A catalog check reached every catalog this session (the start-up check is retried until one does).
    checked_online: bool,
    /// Installed entry id -> the newer tag found by the last update check.
    updates: IndexMap<String, String>,
    /// Installed entry id -> what the last release check knew of the version in use (Settings › Recompilations).
    release_info: HashMap<String, RecompRowRelease>,
    /// Installs / updates running or queued (the last report of each).
    progress: IndexMap<String, RecompProgress>,
    /// The install queue's sending end (installs run one at a time, in the order they were asked for).
    queue_tx: Option<tokio::sync::mpsc::UnboundedSender<QueuedInstall>>,
    /// Recompilations being played: entry id -> the library game.
    playing: IndexMap<String, String>,
    /// Recompilations whose start is being prepared (game files, save copy); reserved before the first await.
    launching: IndexSet<String>,
    /// Setup programs started and not exited yet (a setup that takes the game unpacked reads that folder meanwhile).
    setup_running: IndexSet<String>,
    /// Unpacked game folders (normalized) a Delete answer is checking and moving to the Recycle Bin: no start of a
    /// recompilation whose setup uses one gets in from the check until the folder has moved (answer_image_offer).
    deleting_folders: HashSet<String>,
    /// Developer profiles (recomplauncher.json) by "<id>|<updatedAt>|<dir>".
    profiles: HashMap<String, Option<DeveloperProfile>>,
    /// The titles whose original game was in the library at the last match (None before the first).
    original_titles: Option<HashSet<String>>,
    timers: Vec<JoinHandle<()>>,
    /// Listeners to drop on dispose (the metadata cloud's).
    unsubscribe: Vec<Unsubscribe>,
    /// The start-up check's retries (see start()).
    retry_timer: Option<JoinHandle<()>>,
    match_timer: Option<JoinHandle<()>>,
    matching: Option<SharedJob<()>>,
    match_again: bool,
    /// Holds being moved aside, tested or answered now (a record not in here and not judged was interrupted).
    active_holds: HashSet<String>,
}

pub(crate) struct Inner {
    deps: RecompServiceDeps,
    weak: Weak<Inner>,
    machine: String,
    machine_id: OnceLock<String>,
    controller: CancellationToken,
    http_cache_dir: PathBuf,
    seen_file: PathBuf,
    disposed: AtomicBool,
    root_cell: tokio::sync::OnceCell<PathBuf>,
    state_cell: tokio::sync::OnceCell<Arc<dyn RecompState>>,
    /// The one-time move of the save copies to the Emulation folder (migrate_saves) and the folder check.
    state_init: tokio::sync::Mutex<StateInit>,
    added_read: tokio::sync::OnceCell<()>,
    seen_read: tokio::sync::OnceCell<()>,
    /// Save copies are serialized per recompilation.
    with_lock: KeyedLock,
    digest_cache: Mutex<DigestCache>,
    /// Settings › Recompilations › Import (import_run.rs); made on first use.
    importer: OnceLock<Arc<RecompImporter>>,
    m: Mutex<Mut>,
}

/// `os.hostname()`: this PC's name as the network knows it.
fn hostname() -> String {
    static NAME: std::sync::LazyLock<String> = std::sync::LazyLock::new(crate::host::os::host_name);
    NAME.clone()
}

impl Inner {
    // --- basics ---------------------------------------------------------------------------------------------------

    pub(crate) fn arc(&self) -> Option<Arc<Inner>> {
        self.weak.upgrade()
    }

    pub(crate) fn log(&self) -> &Logger {
        &self.deps.log
    }

    pub(crate) fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    pub(crate) fn now(&self) -> DateTime<Utc> {
        match &self.deps.now {
            Some(now) => now(),
            None => Utc::now(),
        }
    }

    pub(crate) fn now_iso(&self) -> String {
        iso(self.now())
    }

    pub(crate) fn now_fn(&self) -> NowFn {
        match &self.deps.now {
            Some(now) => now.clone(),
            None => Arc::new(Utc::now),
        }
    }

    pub(crate) fn folders(&self) -> KnownFolders {
        match &self.deps.known_folders {
            Some(folders) => folders(),
            None => real_known_folders(),
        }
    }

    pub(crate) fn emulation_dir(&self) -> PathBuf {
        let dir = match &self.deps.emulation_dir {
            Some(dir) => dir(),
            None => default_emulation_dir(&self.deps.user_data),
        };
        resolve(dir)
    }

    pub(crate) fn saves_root(&self) -> PathBuf {
        self.emulation_dir()
            .join(playout_shared::recomp::RECOMP_SAVES_FOLDER)
    }

    pub(crate) fn own_id(&self) -> String {
        self.machine_id
            .get_or_init(|| machine_id_of(&self.deps.user_data))
            .clone()
    }

    pub(crate) fn home(&self) -> PathBuf {
        match &self.deps.homedir {
            Some(home) => home(),
            None => crate::util::paths::home_dir(),
        }
    }

    pub(crate) fn unpacked_setups(&self) -> &[UnpackedGameSetup] {
        match &self.deps.unpacked_game_setups {
            Some(table) => table.as_slice(),
            None => UNPACKED_GAME_SETUPS.as_slice(),
        }
    }

    pub(crate) fn http_cache(&self) -> CachedFetchDeps {
        let mut cache = CachedFetchDeps::new(self.http_cache_dir.clone(), self.deps.log.clone());
        cache.fetch = self.deps.fetch.clone();
        cache.signal = Some(self.controller.clone());
        cache
    }

    /// The Recompilations folder (resolved once).
    pub(crate) async fn root(&self) -> anyhow::Result<PathBuf> {
        let root = self
            .root_cell
            .get_or_try_init(|| async {
                match &self.deps.root {
                    Some(root) => {
                        tokio::fs::create_dir_all(root).await?;
                        Ok::<PathBuf, anyhow::Error>(root.clone())
                    }
                    None => Ok(super::state::resolve_recomp_root(
                        &self.deps.exe_dir,
                        &self.deps.user_data,
                        Default::default(),
                    )
                    .await),
                }
            })
            .await?;
        Ok(root.clone())
    }

    pub(crate) async fn state(&self) -> anyhow::Result<Arc<dyn RecompState>> {
        let st = self
            .state_cell
            .get_or_try_init(|| async {
                let root = self.root().await?;
                Ok::<Arc<dyn RecompState>, anyhow::Error>(super::state::create_recomp_state(&root))
            })
            .await?
            .clone();
        let mut init = self.state_init.lock().await;
        if !init.migrated {
            match self.migrate_saves(&st).await {
                Ok(()) => init.migrated = true,
                Err(err) => self.log().warn_with(
                    "recomp: the save copies could not be switched to the Emulation folder yet",
                    &err,
                ),
            }
        }
        if !init.dirs_checked {
            init.dirs_checked = true;
            if let Err(err) = self.repair_moved_dirs(&st, None).await {
                self.log()
                    .warn_with("recomp: could not check the recompilation folders", &err);
            }
        }
        drop(init);
        Ok(st)
    }

    /// Installed recompilations whose folder was renamed or moved by hand inside the Recompilations folder: their
    /// record points at the folder found now (Open folder, Play, sizes and Delete go there). `only` limits it to one
    /// id.
    pub(crate) async fn repair_moved_dirs(
        &self,
        st: &Arc<dyn RecompState>,
        only: Option<&str>,
    ) -> anyhow::Result<bool> {
        let m = st_read(st).await?;
        let root_dir = self.root().await?;
        let mut found: IndexMap<String, String> = IndexMap::new();
        for (id, rec) in &m.installed {
            if only.is_some_and(|only| id != only) {
                continue;
            }
            let mut claimed: Vec<String> = m
                .installed
                .iter()
                .filter(|(other, _)| *other != id)
                .map(|(_, r)| found.get(&r.id).cloned().unwrap_or_else(|| r.dir.clone()))
                .collect();
            claimed.extend(found.values().cloned());
            if let Some(dir) =
                super::moved_dir::find_moved_recomp_dir(rec, &root_dir, &claimed).await
            {
                found.insert(id.clone(), text(dir));
            }
        }
        if found.is_empty() {
            return Ok(false);
        }
        let log = self.deps.log.clone();
        let moved = found.clone();
        st_update(st, move |mm| {
            for (id, dir) in &moved {
                let Some(r) = mm.installed.get_mut(id) else {
                    continue;
                };
                log.info(format!(
                    "recomp: {id}'s folder {} is gone; it is now {dir}",
                    r.dir
                ));
                // (Game files, saves and programs in the folder went along with it.)
                match super::adopt::follow_folder(r, Path::new(dir)) {
                    Ok(rec) => *r = rec,
                    Err(_) => r.dir = dir.clone(),
                }
            }
        })
        .await?;
        self.changed(found.keys().cloned().collect());
        Ok(true)
    }

    /// Once, when the save copies moved from a chosen cloud folder to the Emulation folder: every installed
    /// recompilation copies its saves (switched on), and what was last synced with the old cloud copy is forgotten —
    /// the first copy then only copies when a side is empty or both are equal, and anything else is a conflict for
    /// the user. The old cloud copy itself is adopted later, per recompilation (sync_now).
    async fn migrate_saves(&self, st: &Arc<dyn RecompState>) -> anyhow::Result<()> {
        if st_read(st).await?.saves_migrated {
            return Ok(());
        }
        st_update(st, |m| {
            if m.saves_migrated {
                return;
            }
            for r in m.installed.values_mut() {
                r.cloud.enabled = true;
                r.cloud.synced_hash = None;
                r.cloud.pending = false;
                r.cloud.error = None;
                r.cloud.conflict = None;
            }
            m.saves_migrated = true;
        })
        .await?;
        Ok(())
    }

    pub(crate) fn changed(&self, ids: Vec<String>) {
        self.deps
            .events
            .emit(PlayOutEvent::RecompChanged(RecompChangedPayload { ids }));
    }

    pub(crate) fn report(&self, p: RecompProgress) {
        self.m.lock().progress.insert(p.id.clone(), p.clone());
        self.deps.events.emit(PlayOutEvent::RecompProgress(p));
    }

    /// Installing or updating (its progress shows).
    pub(crate) fn installing(&self, id: &str) -> bool {
        self.m.lock().progress.get(id).is_some_and(|p| {
            p.phase != RecompProgressPhase::Done && p.phase != RecompProgressPhase::Failed
        })
    }

    /// Settings › Recompilations › Import moving its folder in now.
    pub(crate) fn importing(&self, id: &str) -> bool {
        self.importer
            .get()
            .is_some_and(|importer| importer.importing(id))
    }

    /// Installing, updating, or being imported: no other install, update, uninstall or start of it now.
    pub(crate) fn busy(&self, id: &str) -> bool {
        self.installing(id) || self.importing(id)
    }

    /// Being started or played: its folder and saves are in use.
    pub(crate) fn in_use(&self, id: &str) -> bool {
        let m = self.m.lock();
        m.playing.contains_key(id) || m.launching.contains(id)
    }

    pub(crate) fn game_of(&self, game_id: &str) -> anyhow::Result<Game> {
        self.deps
            .library
            .get_game(game_id)
            .ok_or_else(|| anyhow!("Unknown game"))
    }

    pub(crate) fn catalog(&self) -> Option<Arc<RecompCatalog>> {
        self.m.lock().catalog.clone()
    }

    pub(crate) fn title_key_of(&self, id: &str) -> Option<String> {
        self.m.lock().title_of_entry.get(id).cloned()
    }

    pub(crate) fn entry_of(
        &self,
        id: &str,
        installed: Option<&InstalledRecomp>,
    ) -> Option<RecompEntry> {
        let listed = self
            .m
            .lock()
            .catalog
            .as_ref()
            .and_then(|c| c.entries.get(id).cloned());
        listed.or_else(|| installed.map(|i| stub_entry(id, Some(i))))
    }

    /// The entry of an installed recompilation (the catalog's, else a stub made from its id).
    pub(crate) fn entry_or_stub(&self, id: &str, installed: &InstalledRecomp) -> RecompEntry {
        self.entry_of(id, Some(installed))
            .unwrap_or_else(|| stub_entry(id, Some(installed)))
    }

    pub(crate) async fn installed_of(&self, id: &str) -> anyhow::Result<Option<InstalledRecomp>> {
        let st = self.state().await?;
        Ok(st_read(&st).await?.installed.get(id).cloned())
    }

    pub(crate) async fn require_installed(&self, id: &str) -> anyhow::Result<InstalledRecomp> {
        let Some(mut rec) = self.installed_of(id).await? else {
            return Err(tm_err("mainRecomp.notInstalled"));
        };
        // Its folder was renamed or moved since PlayOut started: find it again.
        if !is_dir(&rec.dir).await {
            let st = self.state().await?;
            if self.repair_moved_dirs(&st, Some(id)).await? {
                if let Some(found) = self.installed_of(id).await? {
                    rec = found;
                }
            }
        }
        Ok(rec)
    }

    pub(crate) async fn profile_of(&self, installed: &InstalledRecomp) -> Option<DeveloperProfile> {
        let key = format!(
            "{}|{}|{}",
            installed.id, installed.updated_at, installed.dir
        );
        let known = self.m.lock().profiles.get(&key).cloned();
        if let Some(known) = known {
            return known;
        }
        let profile = super::gamefiles::read_developer_profile(&installed.dir).await;
        self.m.lock().profiles.insert(key, profile.clone());
        profile
    }

    /// The developer's own program of an install (its recomplauncher.json `start.program`).
    pub(crate) async fn profile_program(&self, installed: &InstalledRecomp) -> Option<String> {
        self.profile_of(installed)
            .await
            .and_then(|p| p.start)
            .and_then(|s| s.program)
            .filter(|p| !p.is_empty())
    }

    /// The entry as the installed release describes itself (its recomplauncher.json needs replace the catalog's).
    pub(crate) async fn effective_entry(
        &self,
        id: &str,
        installed: Option<&InstalledRecomp>,
    ) -> Option<RecompEntry> {
        let entry = self.entry_of(id, installed)?;
        let Some(installed) = installed else {
            return Some(entry);
        };
        match self.profile_of(installed).await {
            Some(profile) if !profile.needs.is_empty() => {
                let needs = super::gamefiles::merge_profile_needs(&entry.needs, &profile.needs);
                Some(RecompEntry { needs, ..entry })
            }
            _ => Some(entry),
        }
    }

    /// A game's recompilation info with the installed entries whose achievements PlayOut can read.
    pub(crate) fn with_achievements(&self, info: GameRecompInfo) -> GameRecompInfo {
        let catalog = self.catalog();
        let ids: Vec<String> = info
            .installed
            .iter()
            .filter(|id| {
                playout_shared::recomp::recomp_achievements_supported(
                    catalog.as_ref().and_then(|c| c.entries.get(id.as_str())),
                )
            })
            .cloned()
            .collect();
        GameRecompInfo {
            achievements: if ids.is_empty() { None } else { Some(ids) },
            ..info
        }
    }

    pub(crate) fn save_ctx(&self, installed: &InstalledRecomp) -> SaveContext {
        SaveContext {
            install: PathBuf::from(&installed.dir),
            folders: self.folders(),
            documents: self.deps.documents.clone(),
        }
    }

    /// A progress report with nothing known yet (`phase: 'queued'`).
    pub(crate) fn base_progress(id: &str) -> RecompProgress {
        RecompProgress {
            id: id.to_string(),
            phase: RecompProgressPhase::Queued,
            progress: None,
            bytes: None,
            total: None,
            message: None,
            warning: None,
        }
    }
}

/// The recompilation service (the API's recompilation methods are its methods, called by the IPC handlers as they
/// are).
pub struct RecompService {
    inner: Arc<Inner>,
}

pub fn create_recomp_service(deps: RecompServiceDeps) -> RecompService {
    let machine = deps.machine.clone().unwrap_or_else(hostname);
    let machine_id = OnceLock::new();
    if let Some(id) = &deps.machine_id {
        let _ = machine_id.set(id.clone());
    }
    let http_cache_dir = deps.user_data.join("cache").join("recomp");
    let seen_file = deps.user_data.join("recomp-seen.json");
    let inner = Arc::new_cyclic(|weak| Inner {
        deps,
        weak: weak.clone(),
        machine,
        machine_id,
        controller: CancellationToken::new(),
        http_cache_dir,
        seen_file,
        disposed: AtomicBool::new(false),
        root_cell: tokio::sync::OnceCell::new(),
        state_cell: tokio::sync::OnceCell::new(),
        state_init: tokio::sync::Mutex::new(StateInit::default()),
        added_read: tokio::sync::OnceCell::new(),
        seen_read: tokio::sync::OnceCell::new(),
        with_lock: create_keyed_lock(),
        digest_cache: Mutex::new(DigestCache::default()),
        importer: OnceLock::new(),
        m: Mutex::new(Mut::default()),
    });
    RecompService { inner }
}

impl RecompService {
    // --- the API (RecompMethods) ------------------------------------------------------------------------------------

    pub async fn get_game_recomps(&self, game_id: &str) -> anyhow::Result<Option<GameRecomps>> {
        self.inner.get_game_recomps(game_id).await
    }

    pub async fn set_preferred_recomp(&self, game_id: &str, recomp_id: &str) -> anyhow::Result<()> {
        self.inner.set_preferred_recomp(game_id, recomp_id).await
    }

    pub async fn install_recomp(&self, recomp_id: &str, tag: Option<&str>) -> anyhow::Result<()> {
        self.inner.install_recomp(recomp_id, tag).await
    }

    pub async fn update_recomp(&self, recomp_id: &str) -> anyhow::Result<()> {
        self.inner.require_installed(recomp_id).await?;
        self.inner.enqueue(recomp_id, None)
    }

    pub async fn set_recomp_version(
        &self,
        recomp_id: &str,
        tag: Option<&str>,
    ) -> anyhow::Result<()> {
        self.inner.set_recomp_version(recomp_id, tag).await
    }

    pub async fn update_all_recomps(&self) -> anyhow::Result<()> {
        self.inner.update_all_recomps().await
    }

    pub async fn check_recomp_updates(&self) -> anyhow::Result<IndexMap<String, String>> {
        self.inner.ensure_catalog().await;
        self.inner.check_updates(true).await
    }

    pub async fn uninstall_recomp(&self, recomp_id: &str) -> anyhow::Result<()> {
        self.inner.uninstall_recomp(recomp_id).await
    }

    /// Start the game's recompilation (preferred unless `recomp_id`); may ask for game files or a save choice first.
    ///
    /// PORT-NOTE: a start that threw in TS (an unknown game, an unreadable manifest) rejected the call; here it
    /// answers `Failed` with the same message, so every caller reads one shape.
    pub async fn launch_recomp(
        &self,
        game_id: &str,
        recomp_id: Option<&str>,
    ) -> RecompLaunchResult {
        match self.inner.launch(game_id, recomp_id, None).await {
            Ok(result) => result,
            Err(err) => RecompLaunchResult::Failed {
                reason: RecompLaunchFailure::Failed,
                message: message(&err),
            },
        }
    }

    pub async fn get_recomp_releases(&self, recomp_id: &str) -> anyhow::Result<Vec<RecompRelease>> {
        self.inner.get_recomp_releases(recomp_id).await
    }

    pub async fn get_recomp_readme(&self, recomp_id: &str) -> anyhow::Result<String> {
        self.inner.get_recomp_readme(recomp_id).await
    }

    pub async fn pick_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
    ) -> anyhow::Result<Vec<GameFileState>> {
        self.inner
            .pick_recomp_game_file(game_id, recomp_id, need_id)
            .await
    }

    pub async fn set_recomp_game_file(
        &self,
        game_id: &str,
        recomp_id: &str,
        need_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<Vec<GameFileState>> {
        self.inner
            .set_game_file(game_id, recomp_id, need_id, path)
            .await
    }

    pub async fn list_recomp_executables(
        &self,
        recomp_id: &str,
    ) -> anyhow::Result<RecompExecutables> {
        self.inner.executables_of(recomp_id).await
    }

    pub async fn set_recomp_executable(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<RecompExecutables> {
        self.inner.require_installed(recomp_id).await?;
        if self.inner.busy(recomp_id) {
            return Err(tm_err("mainRecomp.version.installing"));
        }
        self.inner.set_executable(recomp_id, path).await
    }

    pub async fn pick_recomp_executable(
        &self,
        recomp_id: &str,
    ) -> anyhow::Result<RecompExecutables> {
        self.inner.pick_recomp_executable(recomp_id).await
    }

    pub async fn get_recomp_image_offers(&self) -> anyhow::Result<Vec<RecompImageOffer>> {
        self.inner.pending_image_offers().await
    }

    pub async fn answer_recomp_image_offer(
        &self,
        key: &str,
        answer: RecompImageOfferAnswer,
    ) -> anyhow::Result<RecompAnswerResult> {
        self.inner.answer_image_offer(key, answer).await
    }

    pub async fn ask_recomp_image_delete(
        &self,
        game_id: &str,
        recomp_id: &str,
    ) -> anyhow::Result<RecompImageOffer> {
        self.inner.ask_image_again(game_id, recomp_id).await
    }

    pub async fn get_recomp_held_images(&self) -> anyhow::Result<Vec<RecompHeldImage>> {
        self.inner.held_images().await
    }

    pub async fn answer_recomp_held_image(
        &self,
        hold_id: &str,
        answer: RecompHeldAnswer,
    ) -> anyhow::Result<RecompAnswerResult> {
        self.inner.answer_held(hold_id, answer).await
    }

    pub async fn get_recomp_settings(&self) -> anyhow::Result<RecompSettingsView> {
        self.inner.get_recomp_settings().await
    }

    pub async fn browse_recomps(&self) -> anyhow::Result<RecompBrowseView> {
        self.inner.browse_recomps().await
    }

    pub async fn set_recomp_favorite(&self, recomp_id: &str, favorite: bool) -> anyhow::Result<()> {
        self.inner.set_recomp_favorite(recomp_id, favorite).await
    }

    pub async fn add_recomp_to_library(&self, recomp_id: &str) -> anyhow::Result<String> {
        self.inner.add_recomp_to_library(recomp_id).await
    }

    pub async fn check_recomp_repo(&self, url: &str) -> anyhow::Result<RecompRepoCheck> {
        self.inner.check_recomp_repo(url).await
    }

    pub async fn add_recomp(&self, input: RecompAddInput) -> anyhow::Result<AddRecompResult> {
        self.inner.add_recomp(input).await
    }

    pub async fn remove_added_recomp(
        &self,
        recomp_id: &str,
        uninstall: bool,
    ) -> anyhow::Result<()> {
        self.inner.remove_added_recomp(recomp_id, uninstall).await
    }

    pub async fn read_recomp_clipboard(&self) -> anyhow::Result<String> {
        Ok(self.inner.read_recomp_clipboard().await)
    }

    pub async fn scan_recomp_import(
        &self,
        paths: Option<&[String]>,
    ) -> anyhow::Result<Option<RecompImportScan>> {
        self.inner.scan_recomp_import(paths).await
    }

    pub async fn import_recomps(
        &self,
        items: &[RecompImportRequest],
    ) -> anyhow::Result<RecompImportResult> {
        self.inner.ensure_catalog().await;
        self.inner.importer().run(items).await
    }

    pub async fn cancel_recomp_import(&self) -> anyhow::Result<()> {
        self.inner.importer().cancel();
        Ok(())
    }

    pub async fn refresh_recomp_catalog(&self) -> anyhow::Result<RecompCatalogStatus> {
        self.inner.refresh_recomp_catalog().await
    }

    pub async fn set_recomp_auto_update(&self, recomp_id: &str, on: bool) -> anyhow::Result<()> {
        self.inner.set_recomp_auto_update(recomp_id, on).await
    }

    pub async fn set_recomp_save_paths(
        &self,
        recomp_id: &str,
        paths: Option<&[String]>,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.set_recomp_save_paths(recomp_id, paths).await
    }

    pub async fn add_recomp_save_folder(
        &self,
        recomp_id: &str,
        path: Option<&str>,
    ) -> anyhow::Result<Vec<String>> {
        self.inner.add_recomp_save_folder(recomp_id, path).await
    }

    pub async fn get_recomp_saves(&self, recomp_id: &str) -> anyhow::Result<RecompSaves> {
        self.inner.ensure_catalog().await;
        let rec = self.inner.require_installed(recomp_id).await?;
        self.inner.saves_view(recomp_id, &rec, None).await
    }

    pub async fn find_recomp_save_folders(&self, recomp_id: &str) -> anyhow::Result<RecompSaves> {
        self.inner.ensure_catalog().await;
        self.inner.require_installed(recomp_id).await?;
        self.inner.find_saves(recomp_id).await
    }

    pub async fn set_recomp_cloud(&self, recomp_id: &str, enabled: bool) -> anyhow::Result<()> {
        self.inner.set_recomp_cloud(recomp_id, enabled).await
    }

    pub async fn sync_recomp_saves(&self, recomp_id: &str) -> anyhow::Result<RecompCloudState> {
        let next = self
            .inner
            .sync_now(recomp_id, super::cloud::SyncDirection::Manual)
            .await?;
        self.inner.changed(vec![recomp_id.to_string()]);
        Ok(next)
    }

    pub async fn resolve_recomp_conflict(
        &self,
        recomp_id: &str,
        keep: SaveConflictKeep,
    ) -> anyhow::Result<RecompCloudState> {
        self.inner.resolve_recomp_conflict(recomp_id, keep).await
    }

    pub async fn open_recomp_folder(
        &self,
        recomp_id: &str,
        which: RecompFolderKind,
    ) -> anyhow::Result<()> {
        self.inner.open_recomp_folder(recomp_id, which).await
    }

    // --- the rest of RecompService ------------------------------------------------------------------------------------

    /// The recompilations of a game this PC does not keep in its library (a host-only game shown for Download),
    /// matched with this PC's catalogs: its metadata.recomp. `Some(None)` = none; `None` = the catalogs are not
    /// loaded yet (TS: null and undefined).
    pub fn recomp_for_game(&self, game: &Game) -> Option<Option<GameRecompInfo>> {
        self.inner.recomp_for_game(game)
    }

    /// Resolve the install folder, then load the catalog after `start_delay_ms` and daily (update check,
    /// auto-updates).
    pub fn start(&self) {
        self.inner.start();
    }

    /// The Recompilations folder (resolved once; the VR Mods folder sits beside it).
    ///
    /// PORT-NOTE: TS rejected when the folder given by the `root` seam could not be made; the real resolution never
    /// fails, so this answers the folder it would have used in that one case.
    pub async fn install_root(&self) -> PathBuf {
        match self.inner.root().await {
            Ok(root) => root,
            Err(err) => {
                self.inner
                    .log()
                    .error_with("recomp: no install folder", &err);
                match &self.inner.deps.root {
                    Some(root) => root.clone(),
                    None => self.inner.deps.user_data.join("Recompilations"),
                }
            }
        }
    }

    /// The install folder of an installed recompilation, else None; an error when the manifest cannot be read (the
    /// install sizes keep what they have then, where "not installed" clears it).
    pub async fn try_installed_dir(&self, id: &str) -> anyhow::Result<Option<PathBuf>> {
        let rec = self.inner.installed_of(id).await?;
        Ok(rec.map(|r| PathBuf::from(r.dir)))
    }

    /// The install folder of an installed recompilation, else None (also when the manifest cannot be read).
    pub async fn installed_dir(&self, id: &str) -> Option<PathBuf> {
        match self.inner.installed_of(id).await {
            Ok(rec) => rec.map(|r| PathBuf::from(r.dir)),
            Err(_) => None,
        }
    }

    /// Where an installed recompilation's achievements are read from (recomp/achievements), or None when it is not
    /// installed or PlayOut cannot read its achievements (recomp_achievements_supported).
    pub async fn achievement_source(&self, id: &str) -> Option<RecompAchievementSource> {
        let rec = self.inner.installed_of(id).await.ok().flatten()?;
        let entry = self.inner.entry_of(id, Some(&rec))?;
        if !playout_shared::recomp::recomp_achievements_supported(Some(&entry)) {
            return None;
        }
        Some(RecompAchievementSource {
            recomp_id: id.to_string(),
            title_id: entry.rl.as_ref().and_then(|rl| rl.title_id.clone()),
            folder: entry
                .rl
                .as_ref()
                .and_then(|rl| rl.achievements_folder.clone()),
            install: PathBuf::from(&rec.dir),
            ctx: self.inner.save_ctx(&rec),
            save_templates: rec.save_paths.clone(),
            game_files: rec
                .game_files
                .values()
                .map(|f| PathBuf::from(&f.path))
                .collect(),
        })
    }

    /// Match the library again soon (after a library change; debounced).
    pub fn kick(&self) {
        self.inner.kick();
    }

    /// A game's favourite changed in the library (LibraryService.on_user_favorite): a recompilation's own card (Add
    /// to library) carries it to the recompilation's favourite in the browser.
    pub fn note_library_favorite(&self, game_id: &str) {
        self.inner.note_library_favorite(game_id);
    }

    /// The Emulation folder was moved with its files (Settings › Library): the saves' last-synced hashes still
    /// describe the copies, now in the new folder, so they are kept (a folder chosen without moving forgets them:
    /// manifest_for).
    pub async fn note_emulation_folder_moved(&self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let st = self.inner.state().await?;
        let (from, to) = (text(from), text(to));
        st_update(&st, move |mm| {
            if mm.saves_root.as_deref().is_some_and(|root| {
                !root.is_empty() && normalize_path(root) == normalize_path(&from)
            }) {
                mm.saves_root = Some(to);
            }
        })
        .await?;
        Ok(())
    }

    pub fn dispose(&self) {
        self.inner.dispose();
    }

    /// Test seam: the manifest the service uses, set before its first use (a test's one can fail a write).
    #[cfg(test)]
    pub(crate) fn set_state(&self, state: Arc<dyn RecompState>) {
        assert!(
            self.inner.state_cell.set(state).is_ok(),
            "the service already read its manifest"
        );
    }
}
