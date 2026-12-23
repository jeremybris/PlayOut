// <generated-mods> (keep this block; module list is generated)
pub mod battlenet_progress;
pub mod ea_progress;
pub mod epic_progress;
pub mod gog_progress;
pub mod install_uri;
pub mod log_tail;
pub mod probe_fs;
pub mod queue;
pub mod steam_progress;
pub mod tracker;
pub mod ubisoft_progress;
pub mod xbox_progress;
#[cfg(test)]
mod index_tests;
#[cfg(test)]
mod install_uri_tests;
#[cfg(test)]
mod progress_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod tracker_tests;
// </generated-mods>
// InstallService (docs/ARCHITECTURE.md §4.8): hands an owned, not installed game to its store client's install flow
// (allow-listed protocol URI or the client exe with an argv array) and starts the background tracker for it. The
// tracker's confirming scan is what flips the record to installed; `cancel_install_tracking` only stops watching.
// Installs go through the install queue (queue.rs): while another game downloads, the game waits its turn and is
// only handed to its store once the one before it ended.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexSet;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{
    ClientInfo, Game, InstallProgress, InstallQueueEntry, InstallQueueEntryKind,
    InstallQueueEntrySource, InstallQueueEntryState, InstallResult, InstallState, PlayOutEvent,
    PlayOutEventName, SourceId, StoreSourceId,
};
use tokio_util::sync::CancellationToken;

use crate::accounts::types::{InstallSpec, StoreAccount};
use crate::accounts::AccountsService;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::process_monitor::{find_by_names, parse_tasklist_csv, run_tasklist};
use crate::logger::Logger;
use crate::providers::battlenet::product_db_path;
use crate::providers::epic::default_epic_paths;
use crate::providers::steam::{detect_steam, parse_library_folders};
use crate::services::library_service::LibraryService;
use crate::services::scan_service::{ScanRunOptions, ScanRunReason, ScanService};
use crate::util::fs::{is_directory, is_file, read_text_if_exists};
use crate::util::game_title::display_title;
use crate::util::paths::known_folders;
use playout_shared::api::Unsubscribe;

use self::battlenet_progress::{create_battlenet_probe, BattlenetProbeDeps};
use self::ea_progress::{create_ea_probe, EaInstallIds, EaProbeDeps};
use self::epic_progress::{create_epic_probe, EpicProbeDeps};
use self::gog_progress::{create_gog_probe, GogProbeDeps};
use self::install_uri::{extra_string, is_allowed_install_uri, store_downloads_page};
use self::log_tail::{create_log_tail, CreateLogTailOptions, LogTail};
use self::queue::{
    InstallQueue, InstallQueueItem, InstallQueuePauseMode, InstallQueueRunner, InstallQueueStart,
    InstallQueueStartOptions, InstallQueueStopReason, PauseActiveOptions,
};
use self::steam_progress::{create_steam_probe, SteamProbeDeps};
use self::tracker::{
    create_install_tracker, PartialTrackerTiming, TrackerDeps, TrackerLibrary, TrackerScan,
    TrackerScanOptions, TrackerScanReason, WatchOptions,
};
use self::ubisoft_progress::{create_ubisoft_probe, UbisoftProbeDeps};
use self::xbox_progress::{create_xbox_probe, XboxProbeDeps};

pub use self::tracker::{InstallProbe, InstallTracker, ProbeResult, TrackerTiming};

/// `stdio` of [`SpawnOptions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpawnStdio {
    /// The child's input and output go nowhere.
    #[default]
    Ignore,
    /// The child shares PlayOut's.
    Inherit,
}

/// How [`InstallIo::spawn`] starts the store client (the fields of Node's `SpawnOptions` the install service sets).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpawnOptions {
    pub cwd: Option<PathBuf>,
    /// The client outlives PlayOut: its own process group, nothing of PlayOut's inherited.
    pub detached: bool,
    pub stdio: SpawnStdio,
    /// Start it without a window (never for a store client: its window is the install dialog).
    pub windows_hide: bool,
}

/// The side effects of an install, injectable for tests.
///
/// PORT-NOTE: TS took a `Partial<InstallIo>` laid over the defaults. Here every method has the default as its body,
/// so an implementation overrides only what it replaces ([`DefaultInstallIo`] overrides nothing).
#[async_trait]
pub trait InstallIo: Send + Sync {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        crate::host::host().open_external(uri).await
    }

    /// Start the store client. Resolves once the process was started (the `spawn` event of Node's child process);
    /// an error when it could not be (the `error` event). The process is not waited for (`child.unref()`).
    async fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> anyhow::Result<()> {
        spawn_detached(file, args, options)
    }

    /// Whether a process with this image name (without .exe) runs.
    async fn is_process_running(&self, name: &str) -> bool {
        match run_tasklist().await {
            Ok(text) => !find_by_names(&parse_tasklist_csv(&text), &[name.to_string()]).is_empty(),
            Err(_) => false,
        }
    }

    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}

/// The real side effects: the shell, a child process, the process list, a timer.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultInstallIo;

impl InstallIo for DefaultInstallIo {}

/// Node's `spawn(file, args, options)` followed by `child.unref()`.
fn spawn_detached(file: &str, args: &[String], options: &SpawnOptions) -> anyhow::Result<()> {
    let mut command = std::process::Command::new(file);
    command.args(args);
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    if options.stdio == SpawnStdio::Ignore {
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut flags = 0;
        if options.detached {
            // What libuv sets for `detached: true`.
            flags |= DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        }
        if options.windows_hide {
            flags |= CREATE_NO_WINDOW;
        }
        if flags != 0 {
            command.creation_flags(flags);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if options.detached {
            command.process_group(0);
        }
    }
    // Tokio reaps the child when it exits; dropping the handle neither waits for it nor ends it.
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(false);
    let child = command.spawn()?;
    drop(child);
    Ok(())
}

/// What the install service asks of the store accounts (TS: the inline `accounts` of `InstallDeps`).
pub trait InstallAccounts: Send + Sync {
    fn account(&self, source: StoreSourceId) -> anyhow::Result<Arc<dyn StoreAccount>>;
    fn install_spec(&self, game: &Game, client: &ClientInfo)
        -> anyhow::Result<Option<InstallSpec>>;
    fn install_error(&self, game: &Game, client: &ClientInfo) -> anyhow::Result<String>;
}

impl InstallAccounts for AccountsService {
    fn account(&self, source: StoreSourceId) -> anyhow::Result<Arc<dyn StoreAccount>> {
        AccountsService::account(self, source)
    }

    fn install_spec(
        &self,
        game: &Game,
        client: &ClientInfo,
    ) -> anyhow::Result<Option<InstallSpec>> {
        AccountsService::install_spec(self, game, client)
    }

    fn install_error(&self, game: &Game, client: &ClientInfo) -> anyhow::Result<String> {
        AccountsService::install_error(self, game, client)
    }
}

/// What the install service asks of the scan service (TS `Pick<ScanService, 'run' | 'client'>`): the confirming
/// scan the tracker runs ([`TrackerScan`]), and the store client's detection.
#[async_trait]
pub trait InstallScan: TrackerScan {
    /// Client detection with the 60 s cache (the install service needs the client exe for its command lines).
    async fn client(&self, id: SourceId) -> ClientInfo;
}

#[async_trait]
impl InstallScan for ScanService {
    async fn client(&self, id: SourceId) -> ClientInfo {
        ScanService::client(self, id).await
    }
}

/// The scan service as the tracker's confirming scan (`scan.run(ids, { reason: 'confirm' })`).
#[async_trait]
impl TrackerScan for ScanService {
    async fn run(&self, ids: &[SourceId], options: TrackerScanOptions) -> anyhow::Result<()> {
        let reason = match options.reason {
            TrackerScanReason::Confirm => ScanRunReason::Confirm,
        };
        ScanService::run(
            self,
            Some(ids.to_vec()),
            Some(ScanRunOptions {
                reason: Some(reason),
            }),
        )
        .await?;
        Ok(())
    }
}

/// The library as the tracker reads it (`library.getGame(id)`).
impl TrackerLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }
}

/// Per-store probe factory (`InstallDeps.probe_for`).
pub type ProbeFor = Arc<
    dyn Fn(
            Game,
            StoreSourceId,
            ClientInfo,
        ) -> BoxFuture<'static, anyhow::Result<Option<InstallProbe>>>
        + Send
        + Sync,
>;

pub struct InstallDeps {
    pub library: Arc<LibraryService>,
    pub accounts: Arc<dyn InstallAccounts>,
    pub scan: Arc<dyn InstallScan>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    /// Shared with the streaming service's ROM downloads: one download at a time.
    pub queue: Arc<InstallQueue>,
    pub io: Option<Arc<dyn InstallIo>>,
    /// Per-store probe factory; defaults to the readers in this folder.
    pub probe_for: Option<ProbeFor>,
    pub timing: Option<PartialTrackerTiming>,
}

/// Stores whose probe gives numbers (2 s cadence); the others are state-only (10 s).
pub const MEASURED_SOURCES: [StoreSourceId; 4] = [
    StoreSourceId::Steam,
    StoreSourceId::Gog,
    StoreSourceId::Battlenet,
    StoreSourceId::Ea,
];
/// Confirming-scan interval for stores whose installed scan is a PowerShell run (Xbox: Get-AppxPackage; Ubisoft:
/// registry reads); the default 10 s would spawn powershell.exe several times a minute for the whole install.
pub const POWERSHELL_SCAN_MS: i64 = 45_000;
const POWERSHELL_SOURCES: [StoreSourceId; 2] = [StoreSourceId::Xbox, StoreSourceId::Ubisoft];
/// Stores whose probe reliably sees a fresh install of the game start, so a fresh hand-off the store never shows
/// within the tracker's `unconfirmed_ms` (10 min) was not confirmed there and the queue moves on: Steam (the
/// appmanifest_<appid>.acf appears, queued or downloading), GOG (the `ProductInstall (<id>)` job in a log tail
/// anchored at the hand-off), Battle.net (the uid's product.db entry or `active_installs` handshake) and Epic (the
/// AppName's .item manifest). Not EA (log lines matched on loosely related offer ids and slugs, the service may
/// rename the job), Xbox (an XboxGames folder matched on the display title) or Ubisoft (the Installs registry key,
/// whose id may not be the library's id): their watches, like every resumed one or one without a probe, are only
/// ended by the confirming scan, the store's cancel or the user.
pub const STORE_START_VISIBLE_SOURCES: [StoreSourceId; 4] = [
    StoreSourceId::Steam,
    StoreSourceId::Gog,
    StoreSourceId::Battlenet,
    StoreSourceId::Epic,
];

fn not_from_a_store() -> String {
    t_main("mainInstalls.notFromStore", None)
}

/// A client-log tail positioned at the file's current end, so the probe only ever sees lines written after the
/// hand-off: the last 64 KB of GalaxyClient.log / EADesktopVerbose.log hold the previous install or uninstall of the
/// same product, which would complete or cancel the new watch at its first probe.
async fn anchored_tail(file: &Path) -> Arc<dyn LogTail> {
    let tail = create_log_tail(
        file,
        CreateLogTailOptions {
            lookback_bytes: Some(0),
        },
    );
    tail.read_new().await;
    tail
}

/// JavaScript's `Number(text)` where only a whole, positive number is of use (`Number.isInteger(n) && n > 0`):
/// `None` for anything else.
fn positive_integer(text: &str) -> Option<i64> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let prefixed = |prefix: &str, radix: u32| {
        lower
            .strip_prefix(prefix)
            .filter(|digits| !digits.is_empty())
            .map(|digits| i64::from_str_radix(digits, radix).ok())
    };
    let value = if let Some(parsed) = prefixed("0x", 16)
        .or_else(|| prefixed("0o", 8))
        .or_else(|| prefixed("0b", 2))
    {
        parsed? as f64
    } else {
        // Number() takes a decimal literal only (Rust's parser would also take "inf" and "nan").
        if !text
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
        {
            return None;
        }
        text.parse::<f64>().ok()?
    };
    (value.is_finite() && value.fract() == 0.0 && value > 0.0 && value < 9.007_199_254_740_992e15)
        .then_some(value as i64)
}

/// The default progress reader of each store, built from the client detection and the game's ids.
pub async fn default_probe_for(
    game: &Game,
    source: StoreSourceId,
    _client: &ClientInfo,
    log: &Logger,
) -> anyhow::Result<Option<InstallProbe>> {
    let folders = known_folders();
    let extra = game.extra.as_ref();
    match source {
        StoreSourceId::Steam => {
            let app_id =
                extra_string(extra, "steamAppId").unwrap_or_else(|| game.external_id.clone());
            let Some(app_id) = positive_integer(&app_id) else {
                return Ok(None);
            };
            let detection = detect_steam(Some(log.clone())).await;
            let Some(root) = detection.root.clone().map(PathBuf::from) else {
                return Ok(None);
            };
            Ok(Some(create_steam_probe(SteamProbeDeps {
                app_id,
                libraries: Arc::new(move || {
                    let root = root.clone();
                    async move {
                        let text =
                            read_text_if_exists(root.join("steamapps").join("libraryfolders.vdf"))
                                .await;
                        let mut libraries = vec![root.clone()];
                        if let Some(text) = text {
                            // A file that does not parse: the Steam folder alone.
                            if let Ok(parsed) =
                                parse_library_folders(&text, &root.to_string_lossy())
                            {
                                libraries = parsed.into_iter().map(PathBuf::from).collect();
                            }
                        }
                        let mut existing = Vec::new();
                        for library in libraries {
                            if is_directory(library.join("steamapps")).await {
                                existing.push(library);
                            }
                        }
                        existing
                    }
                    .boxed()
                }),
            })))
        }
        StoreSourceId::Epic => {
            let app_name =
                extra_string(extra, "epicAppName").unwrap_or_else(|| game.external_id.clone());
            Ok(Some(create_epic_probe(EpicProbeDeps {
                app_name,
                manifests_dir: PathBuf::from(default_epic_paths().manifests_dir),
            })))
        }
        StoreSourceId::Gog => {
            let product_id =
                extra_string(extra, "gogProductId").unwrap_or_else(|| game.external_id.clone());
            let log_file = folders
                .program_data
                .join("GOG.com")
                .join("Galaxy")
                .join("logs")
                .join("GalaxyClient.log");
            let tail = anchored_tail(&log_file).await;
            Ok(Some(create_gog_probe(GogProbeDeps {
                product_id,
                log_file,
                tail: Some(tail),
            })))
        }
        StoreSourceId::Battlenet => Ok(extra_string(extra, "uid").map(|uid| {
            create_battlenet_probe(BattlenetProbeDeps {
                uid,
                db_path: PathBuf::from(product_db_path()),
            })
        })),
        StoreSourceId::Ea => {
            let log_file = folders
                .local_app_data
                .join("Electronic Arts")
                .join("EA Desktop")
                .join("Logs")
                .join("EADesktopVerbose.log");
            let tail = anchored_tail(&log_file).await;
            Ok(Some(create_ea_probe(EaProbeDeps {
                ids: EaInstallIds {
                    offer_id: extra_string(extra, "eaOfferId"),
                    slug: extra_string(extra, "eaSlug"),
                    software_id: extra_string(extra, "eaSoftwareId"),
                    content_id: extra_string(extra, "contentId"),
                },
                log_file,
                tail: Some(tail),
            })))
        }
        StoreSourceId::Xbox => Ok(Some(create_xbox_probe(XboxProbeDeps {
            title: game.title.clone(),
            ..Default::default()
        }))),
        StoreSourceId::Ubisoft => {
            let id = extra_string(extra, "ubisoftId").unwrap_or_else(|| game.external_id.clone());
            let numeric = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            Ok(numeric.then(|| create_ubisoft_probe(UbisoftProbeDeps { id, read_key: None })))
        }
    }
}

/// What a second Install of the game installing now came to (TS `InstallResult | 'queue'`).
enum Resend {
    Result(InstallResult),
    /// The game is no longer the active, watched one: it goes through the queue like any other Install.
    Queue,
}

fn failed(error: String) -> InstallResult {
    InstallResult {
        ok: false,
        error: Some(error),
        queued: None,
    }
}

fn succeeded() -> InstallResult {
    InstallResult {
        ok: true,
        error: None,
        queued: None,
    }
}

/// Node's `dirname(file)`.
fn dirname(file: &str) -> PathBuf {
    match Path::new(file).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

struct Inner {
    library: Arc<LibraryService>,
    accounts: Arc<dyn InstallAccounts>,
    scan: Arc<dyn InstallScan>,
    events: Arc<EventBus>,
    log: Logger,
    queue: Arc<InstallQueue>,
    io: Arc<dyn InstallIo>,
    probe_for: ProbeFor,
    tracker: InstallTracker,
    /// The runtime the service was made on, for a pause asked from a thread that has none.
    runtime: Option<tokio::runtime::Handle>,
    /// Removes the 'library:changed' listener (taken by `dispose`).
    off_library: Mutex<Option<Unsubscribe>>,
}

impl Inner {
    /// Run the spec: the allow-listed URI, or the client command (with its follow-up URI) for GOG and Battle.net.
    /// `Ok(Some(text))`: why it was not run.
    async fn execute(&self, game: &Game, spec: &InstallSpec) -> anyhow::Result<Option<String>> {
        let (file, args, requires_process, follow_up_uri, follow_up_delay_ms) = match spec {
            InstallSpec::Uri { uri } => {
                if !is_allowed_install_uri(uri) {
                    let scheme = uri.split(':').next().unwrap_or("");
                    return Ok(Some(t_main(
                        "mainDialogs.refusedScheme",
                        Some(&translate_vars! { "scheme" => scheme }),
                    )));
                }
                self.log.info(format!("{}: opening {uri}", game.title));
                self.io.open_external(uri).await?;
                return Ok(None);
            }
            InstallSpec::Exec {
                file,
                args,
                requires_process,
                follow_up_uri,
                follow_up_delay_ms,
            } => (
                file,
                args,
                // `spec.requiresProcess && ...`, `spec.followUpUri ? ...`: an empty text is none.
                requires_process.as_deref().filter(|name| !name.is_empty()),
                follow_up_uri.as_deref().filter(|uri| !uri.is_empty()),
                *follow_up_delay_ms,
            ),
        };
        if !is_file(file).await {
            return Ok(Some(t_main(
                "mainInstalls.clientNotFound",
                Some(&translate_vars! { "file" => file }),
            )));
        }
        if let Some(program) = requires_process {
            if !self.io.is_process_running(program).await {
                let Some(follow_up) = follow_up_uri else {
                    return Ok(Some(t_main(
                        "mainInstalls.clientNotRunning",
                        Some(&translate_vars! { "program" => program }),
                    )));
                };
                if !is_allowed_install_uri(follow_up) {
                    return Ok(Some(t_main("mainDialogs.refusedUrl", None)));
                }
                self.log.info(format!(
                    "{}: {program} is not running; opening {follow_up}",
                    game.title
                ));
                self.io.open_external(follow_up).await?;
                return Ok(None);
            }
        }
        self.log
            .info(format!("{}: running {file} {}", game.title, args.join(" ")));
        self.io
            .spawn(
                file,
                args,
                &SpawnOptions {
                    cwd: Some(dirname(file)),
                    detached: true,
                    stdio: SpawnStdio::Ignore,
                    windows_hide: false,
                },
            )
            .await?;
        match follow_up_uri {
            Some(uri) if is_allowed_install_uri(uri) => {
                let io = self.io.clone();
                let log = self.log.clone();
                let title = game.title.clone();
                let uri = uri.to_string();
                let delay = follow_up_delay_ms.unwrap_or(0);
                // Not waited for (TS `void io.sleep(...).then(...)`).
                tokio::spawn(async move {
                    io.sleep(delay).await;
                    if let Err(err) = crate::main_process::caught(io.open_external(&uri)).await {
                        log.warn(format!("{title}: follow-up {uri} failed: {err}"));
                    }
                });
            }
            Some(uri) => {
                // The client was started, so the hand-off stands; only the page it should have shown is missing.
                self.log.warn(format!(
                    "{}: follow-up {}: URL is not on the install allow-list; not opened",
                    game.title,
                    uri.split(':').next().unwrap_or("")
                ));
            }
            None => {}
        }
        Ok(None)
    }

    /// Why this game cannot be installed now (installed, not from a store, no install form), or `None`.
    async fn refusal(&self, game: &Game) -> anyhow::Result<Option<String>> {
        if game.installed {
            return Ok(Some(t_main(
                "mainInstalls.alreadyInstalled",
                Some(&translate_vars! { "title" => &game.title }),
            )));
        }
        if game.source.as_store().is_none() {
            // 'manual' and 'rom'.
            return Ok(Some(not_from_a_store()));
        }
        let client = self.scan.client(game.source).await;
        if self.accounts.install_spec(game, &client)?.is_none() {
            return Ok(Some(self.accounts.install_error(game, &client)?));
        }
        Ok(None)
    }

    async fn build_probe(
        &self,
        game: &Game,
        source: StoreSourceId,
        client: &ClientInfo,
    ) -> Option<InstallProbe> {
        match (self.probe_for)(game.clone(), source, client.clone()).await {
            Ok(probe) => probe,
            Err(err) => {
                self.log.warn(format!(
                    "{}: no progress reader ({err}); the scan will confirm",
                    game.title
                ));
                None
            }
        }
    }

    /// Start the watch: `done` settles when it ends (done, failed or cancelled), so the queue moves on; `stop`
    /// cancels exactly this watch (nothing when the game was watched already, so the watch is not this start's to
    /// stop). The queue holds the watch: no timer ends it once the store was asked (it may download where PlayOut
    /// cannot see it), except a fresh hand-off to a store in STORE_START_VISIBLE_SOURCES that never shows the
    /// install (tracker `expect_store_start`: the user did not confirm it there, the queue moves on).
    fn watch(
        &self,
        game: &Game,
        source: StoreSourceId,
        probe: Option<InstallProbe>,
        resumed: bool,
    ) -> anyhow::Result<InstallQueueStart> {
        let account = self.accounts.account(source)?;
        let store_name = account.store_name();
        let (ended, end) = tokio::sync::oneshot::channel::<()>();
        let ended = Mutex::new(Some(ended));
        let expect_store_start =
            !resumed && probe.is_some() && STORE_START_VISIBLE_SOURCES.contains(&source);
        let handle = self.tracker.start(WatchOptions {
            game: game.clone(),
            source,
            confirm_message: if resumed {
                t_main(
                    "mainInstalls.installingThrough",
                    Some(&translate_vars! { "store" => &store_name }),
                )
            } else {
                account.confirm_message()
            },
            store_name,
            probe,
            measured: MEASURED_SOURCES.contains(&source),
            scan_ms: POWERSHELL_SOURCES
                .contains(&source)
                .then_some(POWERSHELL_SCAN_MS),
            hold_when_stalled: Some(true),
            expect_store_start: Some(expect_store_start),
            on_end: Some(Arc::new(move || {
                if let Some(ended) = ended.lock().take() {
                    let _ = ended.send(());
                }
            })),
        });
        Ok(InstallQueueStart {
            error: None,
            done: Some(
                async move {
                    if end.await.is_err() {
                        // The tracker was disposed (PlayOut quits) without calling `on_end`: the watch never
                        // "ends", so the game keeps its place at the front of the queue for the next run.
                        futures::future::pending::<()>().await;
                    }
                    None
                }
                .boxed(),
            ),
            stop: Some(Arc::new(move |_reason: Option<InstallQueueStopReason>| {
                handle.cancel();
            })),
        })
    }

    /// The queue's start: hand the game to its store and start the watch (`done`, `stop`). A watch of the game
    /// found already is joined (the run ends when it ends). `signal` (the queue's run): once cancelled, nothing more
    /// is done after the await that noticed it, and no watch is made. `handed_off` is called once the store was
    /// asked (the queue saves it, so a restart from here on only resumes the watch).
    async fn hand_off(
        &self,
        game: &Game,
        source: StoreSourceId,
        signal: &CancellationToken,
        handed_off: &(dyn Fn() + Send + Sync),
    ) -> anyhow::Result<InstallQueueStart> {
        let client = self.scan.client(source.into()).await;
        if signal.is_cancelled() {
            return Ok(InstallQueueStart::default());
        }
        let Some(spec) = self.accounts.install_spec(game, &client)? else {
            return Ok(InstallQueueStart {
                error: Some(self.accounts.install_error(game, &client)?),
                ..Default::default()
            });
        };
        // The probe is built before the hand-off so a log tail is anchored at the client's current output: nothing
        // the client wrote earlier about this product can end the new watch.
        let tracked = self.tracker.has(&game.id);
        let probe = if tracked {
            None
        } else {
            self.build_probe(game, source, &client).await
        };
        if signal.is_cancelled() {
            return Ok(InstallQueueStart::default());
        }
        match self.execute(game, &spec).await {
            Ok(Some(error)) => {
                return Ok(InstallQueueStart {
                    error: Some(error),
                    ..Default::default()
                })
            }
            Ok(None) => handed_off(),
            Err(err) => {
                let message = err.to_string();
                self.log.error(format!(
                    "{}: install hand-off failed: {message}",
                    game.title
                ));
                return Ok(InstallQueueStart {
                    error: Some(t_main(
                        "mainInstalls.couldNotStart",
                        Some(&translate_vars! { "error" => message }),
                    )),
                    ..Default::default()
                });
            }
        }
        // Removed during the hand-off: the store has it (nothing to take back), but it is not watched.
        if signal.is_cancelled() {
            return Ok(InstallQueueStart::default());
        }
        self.watch(game, source, probe, false)
    }

    /// The queue's active entry is this game and its run's watch is tracked.
    fn owning(&self, game_id: &str) -> bool {
        self.queue.active_id().as_deref() == Some(game_id) && self.tracker.has(game_id)
    }

    /// A second Install of the game installing now: the hand-off is sent to the store again and the queue run's
    /// watch is kept. Never makes a watch: `Queue` when, after an await, the game is no longer the active, watched
    /// one (its watch ended or it was removed meanwhile), so the caller goes through the queue like any other
    /// Install.
    async fn resend(&self, game: &Game, source: StoreSourceId) -> anyhow::Result<Resend> {
        let client = self.scan.client(source.into()).await;
        if !self.owning(&game.id) {
            return Ok(Resend::Queue);
        }
        let Some(spec) = self.accounts.install_spec(game, &client)? else {
            return Ok(Resend::Result(failed(
                self.accounts.install_error(game, &client)?,
            )));
        };
        match self.execute(game, &spec).await {
            Ok(Some(error)) => return Ok(Resend::Result(failed(error))),
            Ok(None) => {}
            Err(err) => {
                let message = err.to_string();
                self.log.error(format!(
                    "{}: install hand-off failed: {message}",
                    game.title
                ));
                return Ok(Resend::Result(failed(t_main(
                    "mainInstalls.couldNotStart",
                    Some(&translate_vars! { "error" => message }),
                ))));
            }
        }
        // The store was asked again; when the watch ended meanwhile, the queue takes the game (a repeated hand-off
        // of a game the store already has is harmless, an unwatched one would download next to the queue's next
        // game).
        Ok(if self.owning(&game.id) {
            Resend::Result(succeeded())
        } else {
            Resend::Queue
        })
    }

    /// Waiting store games that became installed (installed straight in the store, or by another PC) leave the
    /// queue at once; the active one is left to its watch, whose confirming scan ends it.
    fn on_library_changed(&self) {
        let active_id = self.queue.active_id();
        for entry in self.queue.list() {
            if entry.kind != InstallQueueEntryKind::Store
                || entry.state != InstallQueueEntryState::Waiting
                || Some(&entry.game_id) == active_id.as_ref()
            {
                continue;
            }
            if !self
                .library
                .get_game(&entry.game_id)
                .is_some_and(|game| game.installed)
            {
                continue;
            }
            self.log.info(format!(
                "{}: installed outside the install queue; removed from it",
                entry.title
            ));
            self.queue.remove(&entry.game_id);
        }
    }
}

/// The install queue's runner of store installs (`deps.queue.register('store', ...)`).
struct StoreRunner {
    inner: Arc<Inner>,
}

#[async_trait]
impl InstallQueueRunner for StoreRunner {
    async fn start(
        &self,
        entry: InstallQueueEntry,
        options: InstallQueueStartOptions,
    ) -> anyhow::Result<InstallQueueStart> {
        let inner = &self.inner;
        let Some(game) = inner.library.get_game(&entry.game_id) else {
            return Ok(InstallQueueStart {
                error: Some(t_main(
                    "mainInstalls.notInLibrary",
                    Some(&translate_vars! { "title" => &entry.title }),
                )),
                ..Default::default()
            });
        };
        // 'manual' and 'rom'.
        let Some(source) = game.source.as_store() else {
            return Ok(InstallQueueStart {
                error: Some(not_from_a_store()),
                ..Default::default()
            });
        };
        // A watch of this game already running (started outside the queue) is joined, not replaced: `done` follows
        // it and `stop` leaves it alone, since it is not this start's. A resumed entry whose hand-off was not saved
        // as done (PlayOut closed before or during it) gets the full hand-off: the store may never have been asked.
        if !options.resumed || !options.handed_off {
            return inner
                .hand_off(
                    &game,
                    source,
                    &options.signal,
                    options.mark_handed_off.as_ref(),
                )
                .await;
        }
        // PlayOut closed during the install: the store still has it, so only the watch starts again.
        let client = inner.scan.client(game.source).await;
        if options.signal.is_cancelled() {
            return Ok(InstallQueueStart::default());
        }
        let probe = inner.build_probe(&game, source, &client).await;
        if options.signal.is_cancelled() {
            return Ok(InstallQueueStart::default());
        }
        inner.watch(&game, source, probe, true)
    }

    fn report_error(&self, entry: &InstallQueueEntry, message: &str) {
        let Some(source) = entry.source.as_store() else {
            // 'host'.
            return;
        };
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        self.inner
            .events
            .emit(PlayOutEvent::InstallProgress(InstallProgress {
                game_id: entry.game_id.clone(),
                source,
                state: InstallState::Failed,
                percent: None,
                bytes_done: None,
                bytes_total: None,
                message: Some(message.to_string()),
                stalled: None,
                started_at: at.clone(),
                updated_at: at,
            }));
    }

    fn skip(&self, entry: &InstallQueueEntry) -> bool {
        match self.inner.library.get_game(&entry.game_id) {
            Some(game) => game.installed,
            None => true,
        }
    }

    // PlayOut cannot pause a store's download: it stays the active one (one download at a time) and the store's
    // downloads page opens so the user pauses it there. Nothing opens again for an entry resumed after a restart.
    fn pause_active(
        &self,
        entry: &InstallQueueEntry,
        options: PauseActiveOptions,
    ) -> InstallQueuePauseMode {
        if !options.resumed {
            if let Some(source) = entry.source.as_store() {
                let uri = store_downloads_page(source);
                if is_allowed_install_uri(&uri) {
                    let inner = &self.inner;
                    inner.log.info(format!(
                        "{}: paused; opening {uri} to pause it in {}",
                        entry.title, entry.from
                    ));
                    let io = inner.io.clone();
                    let log = inner.log.clone();
                    let title = entry.title.clone();
                    // Not waited for (TS `void io.openExternal(uri).catch(...)`).
                    let open = async move {
                        if let Err(err) = crate::main_process::caught(io.open_external(&uri)).await
                        {
                            log.warn(format!("{title}: could not open {uri}: {err}"));
                        }
                    };
                    match tokio::runtime::Handle::try_current()
                        .ok()
                        .or_else(|| inner.runtime.clone())
                    {
                        Some(runtime) => {
                            runtime.spawn(open);
                        }
                        None => inner.log.warn(format!(
                            "{}: no async runtime to open the store's downloads page with",
                            entry.title
                        )),
                    }
                }
            }
        }
        InstallQueuePauseMode::Hold
    }
}

pub struct InstallService {
    inner: Arc<Inner>,
}

pub fn create_install_service(deps: InstallDeps) -> InstallService {
    let io: Arc<dyn InstallIo> = deps.io.unwrap_or_else(|| Arc::new(DefaultInstallIo));
    let log = deps.log;
    let tracker = create_install_tracker(TrackerDeps {
        library: deps.library.clone(),
        scan: deps.scan.clone(),
        // Another handle on the same bus.
        events: (*deps.events).clone(),
        log: log.clone(),
        timing: deps.timing,
        now: None,
    });
    let probe_for: ProbeFor = deps.probe_for.unwrap_or_else(|| {
        let log = log.clone();
        Arc::new(
            move |game: Game, source: StoreSourceId, client: ClientInfo| {
                let log = log.clone();
                async move { default_probe_for(&game, source, &client, &log).await }.boxed()
            },
        )
    });
    let inner = Arc::new(Inner {
        library: deps.library,
        accounts: deps.accounts,
        scan: deps.scan,
        events: deps.events,
        log,
        queue: deps.queue,
        io,
        probe_for,
        tracker,
        runtime: tokio::runtime::Handle::try_current().ok(),
        off_library: Mutex::new(None),
    });

    // The listener holds the service weakly: the bus does not keep a dropped service alive.
    let weak = Arc::downgrade(&inner);
    let off_library = inner
        .events
        .on(PlayOutEventName::LibraryChanged, move |_event| {
            if let Some(inner) = weak.upgrade() {
                inner.on_library_changed();
            }
        });
    *inner.off_library.lock() = Some(off_library);

    inner.queue.register(
        InstallQueueEntryKind::Store,
        Arc::new(StoreRunner {
            inner: inner.clone(),
        }),
    );

    InstallService { inner }
}

impl InstallService {
    pub async fn install_game(&self, id: &str) -> anyhow::Result<InstallResult> {
        let inner = &self.inner;
        let game = inner.library.require_game(id)?;
        let error = inner.refusal(&game).await?;
        let source = match (error, game.source.as_store()) {
            (Some(error), _) => return Ok(failed(error)),
            // 'manual' and 'rom'.
            (None, None) => return Ok(failed(not_from_a_store())),
            (None, Some(source)) => source,
        };
        // A second Install of the game installing now re-sends the hand-off; it never makes a watch of its own
        // (only the queue's run does), so when the game stopped being the active, watched one meanwhile it is
        // queued instead.
        if inner.owning(&game.id) {
            if let Resend::Result(result) = inner.resend(&game, source).await? {
                return Ok(result);
            }
            let Some(now) = inner.library.get_game(&game.id) else {
                return Ok(failed(t_main(
                    "mainInstalls.notInLibraryGame",
                    Some(&translate_vars! { "title" => &game.title }),
                )));
            };
            if now.installed {
                return Ok(failed(t_main(
                    "mainInstalls.alreadyInstalled",
                    Some(&translate_vars! { "title" => &game.title }),
                )));
            }
        }
        let added = inner
            .queue
            .add(InstallQueueItem {
                game_id: game.id.clone(),
                title: display_title(&game),
                kind: InstallQueueEntryKind::Store,
                source: InstallQueueEntrySource::from(source),
                from: inner.accounts.account(source)?.store_name(),
            })
            .await;
        if let Some(error) = added.error {
            return Ok(failed(error));
        }
        Ok(InstallResult {
            ok: true,
            error: None,
            queued: (added.position > 0).then_some(added.position),
        })
    }

    /// Out of the install queue: a waiting game leaves it, the installing one stops being tracked.
    pub fn cancel_install_tracking(&self, id: &str) {
        self.inner.queue.remove(id);
    }

    pub fn get_installs(&self) -> Vec<InstallProgress> {
        self.inner.tracker.list()
    }

    /// Game ids with an active watch or waiting in the install queue (the owned import must not delete their
    /// records).
    pub fn tracked_game_ids(&self) -> Vec<String> {
        let mut ids: IndexSet<String> = self
            .inner
            .tracker
            .list()
            .into_iter()
            .map(|progress| progress.game_id)
            .collect();
        ids.extend(
            self.inner
                .queue
                .list()
                .into_iter()
                .filter(|entry| entry.kind == InstallQueueEntryKind::Store)
                .map(|entry| entry.game_id),
        );
        ids.into_iter().collect()
    }

    pub fn get_install_queue(&self) -> Vec<InstallQueueEntry> {
        self.inner.queue.list()
    }

    pub fn remove_from_install_queue(&self, id: &str) {
        self.inner.queue.remove(id);
    }

    /// `delta`: -1 (one place earlier) or 1 (one place later).
    pub fn move_in_install_queue(&self, id: &str, delta: i32) {
        self.inner.queue.move_(id, delta);
    }

    /// Pause one game of the install queue (`None`: every game); see `InstallQueue::pause`.
    pub fn pause_install(&self, id: Option<&str>) {
        self.inner.queue.pause(id);
    }

    /// Resume one paused game (`None`: every one).
    pub fn resume_install(&self, id: Option<&str>) {
        self.inner.queue.resume(id);
    }

    /// powerMonitor suspend.
    pub fn pause(&self) {
        self.inner.tracker.pause();
    }

    /// powerMonitor resume.
    pub fn resume(&self) {
        self.inner.tracker.resume();
    }

    pub fn dispose(&self) {
        if let Some(off_library) = self.inner.off_library.lock().take() {
            off_library();
        }
        self.inner.tracker.dispose();
    }
}
