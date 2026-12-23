//! PeerParty (LAN play for games without it, and split-screen: several copies of the game on this PC, joined over the
//! same LAN hook): which installed games may be started through it, starting one (PeerParty is downloaded or updated
//! first) and the session while it runs. Both modes use the same list of games and one session at a time. Offline
//! Mode (Settings > Library) starts every PC game without anti-cheat through another build, code-reviewer-x/PeerParty's
//! nightly (offline_release.rs, its own folder), from Play (play_offline); it shares the one session at a time.
//!
//! Port of `src/main/peerparty/service.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::launch_options::{
    chosen_option, game_with_option, remembered_run, ChosenOptionOptions, LaunchContext,
    RememberedRun, DEFAULT_OPTION_ID,
};
use playout_shared::peerparty::{
    split_screen_plan, OfflineModeStatus, OfflinePlayOutcome, PeerPartyBlock, PeerPartyCompatible,
    PeerPartyMode, PeerPartyPlayOptions, PeerPartyProgress, PeerPartyProgressPhase,
    PeerPartyService as PeerPartyServiceId, PeerPartySession, PeerPartySessionMode,
    PeerPartyStatus, PeerPartyStatusOffline, PEERPARTY_FOLDER, PEERPARTY_OFFLINE_FOLDER,
};
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, LaunchErrorPayload, LaunchResult, LaunchSpec,
    PeerpartyOfflineNoticePayload, PeerpartySessionPayload, PlayOutEvent, SourceId,
};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::eligibility::{
    offline_falls_through, peer_party_eligibility, EligibilityPurpose, PeerPartyProbe,
    PeerPartyVerdict,
};
use super::exe::ExeIo;
use super::launch::{
    build_peer_party_command, peer_party_failure, BuildPeerPartyCommandOptions,
    BuildPeerPartyCommandSplit, PeerPartyCommand, ProcessEnv,
};
use super::prefs::{ensure_portable_prefs, DATA_DIR_NAME};
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::launcher::{safe_handoff_dir, SpawnError};
use crate::launcher::process_monitor::ProcessInfo;
use crate::launcher::types::{
    BeforeGameLaunchFn, BeforeGameLaunchOptions, ChildProcess, LaunchBlockedFn, LaunchOptions,
    LaunchedOption, LauncherService, TrackOptions,
};
use crate::logger::Logger;
use crate::metadata_cloud::github::Fetch;
use crate::services::library_service::LibraryService;
use crate::upgrades::anticheat::FsIo;
use crate::util::fs::{error_code, node_platform, SleepFn};
use crate::util::paths::resolve;

// ---------------------------------------------------------------------------
// Dependencies
// ---------------------------------------------------------------------------

/// The library as PeerParty reads it (TS: `{ getGame, getGameView?, games? }`).
pub trait PeerPartyLibrary: Send + Sync {
    fn get_game(&self, id: &str) -> Option<Game>;
    /// The game as the screens show it. Optional in TS: without it the stored game is used.
    fn get_game_view(&self, _id: &str) -> Option<Game> {
        None
    }
    /// Every game of the library (Filters > L.A.N. Party). Optional in TS: without it no game is listed.
    fn games(&self) -> Vec<Game> {
        Vec::new()
    }
}

impl PeerPartyLibrary for LibraryService {
    fn get_game(&self, id: &str) -> Option<Game> {
        LibraryService::get_game(self, id)
    }

    fn get_game_view(&self, id: &str) -> Option<Game> {
        LibraryService::get_game_view(self, id)
    }

    fn games(&self) -> Vec<Game> {
        LibraryService::games(self)
    }
}

/// The file seams of the folder scan (TS: the inline `io?: { fs?: FsIo; exe?: ExeIo }`).
#[derive(Clone, Default)]
pub struct PeerPartyIo {
    pub fs: Option<Arc<dyn FsIo>>,
    pub exe: Option<Arc<dyn ExeIo>>,
}

/// What PeerParty is spawned with (Node's `SpawnOptions`, the parts this service sets).
///
/// PORT-NOTE: Node took `stdio: ['ignore', 'ignore', fd]`; here stdin and stdout always go nowhere and `stderr` is
/// the open launch log (None: nowhere).
#[derive(Debug)]
pub struct PeerPartySpawnOptions {
    pub cwd: String,
    pub env: ProcessEnv,
    /// PeerParty outlives PlayOut.
    pub detached: bool,
    pub windows_hide: bool,
    /// A file, not a pipe, takes PeerParty's error line: a pipe broken when PlayOut quits could end it.
    pub stderr: Option<std::fs::File>,
}

/// Every running process (busy check, Steam check).
pub type ProcessesFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Vec<ProcessInfo>>> + Send + Sync>;
/// Opens a URL with the shell (steam://open/main).
pub type OpenExternalFn = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `spawn(file, args, options)`.
///
/// PORT-NOTE: answers at once with the child or the error (Node reported both later, through the child's `'spawn'`
/// and `'error'` events), as the launcher's `LaunchIo::spawn` does.
pub type SpawnFn = Arc<
    dyn Fn(&str, &[String], PeerPartySpawnOptions) -> Result<ChildProcess, SpawnError>
        + Send
        + Sync,
>;
/// Tests: replace the folder scan.
pub type ProbeFn =
    Arc<dyn Fn(&Game) -> BoxFuture<'static, anyhow::Result<PeerPartyProbe>> + Send + Sync>;
/// Tests: replace the anti-cheat scan made again before every start.
pub type AntiCheatProbeFn =
    Arc<dyn Fn(&Game) -> BoxFuture<'static, anyhow::Result<AntiCheatProbe>> + Send + Sync>;
/// Windows: ask PeerParty (pid) to close its session window.
pub type CloseGentlyFn = Arc<dyn Fn(u32) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// Linux: send a signal (`"SIGTERM"`, `"SIGKILL"`) to one process.
pub type SignalFn = Arc<dyn Fn(u32, &str) + Send + Sync>;
/// Whether Offline Mode is on.
pub type OfflineModeFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct PeerPartyServiceDeps {
    pub library: Arc<dyn PeerPartyLibrary>,
    /// `launch`: an Offline Mode start PeerParty refused or failed early starts the game normally through it.
    ///
    /// PORT-NOTE: TS took `running` and `track`, with `stop` and `launch` optional; the Rust trait always has all
    /// four, so the "no stop" / "no launch" branches of the original cannot be taken.
    pub launcher: Arc<dyn LauncherService>,
    pub events: EventBus,
    pub log: Logger,
    pub user_data: PathBuf,
    /// Every running process (busy check, Steam check).
    pub processes: ProcessesFn,
    /// Why the game must not start now (an Upgrade menu action), else None.
    pub launch_blocked: Option<LaunchBlockedFn>,
    /// Opens a URL with the shell (steam://open/main).
    pub open_external: OpenExternalFn,
    pub fetch: Option<Fetch>,
    pub io: Option<PeerPartyIo>,
    pub spawn: Option<SpawnFn>,
    pub sleep: Option<SleepFn>,
    /// Tests: replace the folder scan.
    pub probe: Option<ProbeFn>,
    /// Tests: replace the anti-cheat scan made again before every start.
    pub probe_anti_cheat: Option<AntiCheatProbeFn>,
    /// The system PeerParty runs on (default: this one): which build is downloaded, and how processes are named.
    pub platform: Option<String>,
    /// Windows: ask PeerParty (pid) to close its session window, as its own Close button does. Default:
    /// `taskkill /PID` without /F (a close message to its windows). Not used on Linux, where PeerParty takes SIGTERM
    /// as a crash and dies at once without closing its copies: there the copies themselves are signalled (see
    /// `signal`).
    pub close_gently: Option<CloseGentlyFn>,
    /// Linux: send a signal to one process (default: kill(2), a process already gone is ignored).
    pub signal: Option<SignalFn>,
    /// Whether Offline Mode is on (Settings > Library, on a system that has it). Default: off.
    pub offline_mode: Option<OfflineModeFn>,
    /// Before an Offline Mode start, as before a normal one (PC Saves): an error refuses the start.
    ///
    /// PORT-NOTE: the hook cannot fail here (as `LauncherDeps::before_game_launch`), so the TS `catch` around it,
    /// which only logged, has nothing to catch.
    pub before_game_launch: Option<BeforeGameLaunchFn>,
}

/// The anti-cheat part of a folder scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AntiCheatProbe {
    pub anti_cheat: Vec<String>,
    pub anti_cheat_complete: bool,
    pub anti_cheat_error: Option<bool>,
}

/// `play_offline`'s options (TS: the inline `{ launchOptionId?: string }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlayOfflineOptions {
    pub launch_option_id: Option<String>,
}

/// `refresh_offline`'s options (TS: the inline `{ force?: boolean }`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RefreshOfflineOptions {
    pub force: Option<bool>,
}

/// Bumped when the scan's rules change, so older cached answers are scanned again.
pub const SCAN_VERSION: i64 = 1;
/// A scan taking longer than this is noted in the log.
const SCAN_SLOW_MS: u64 = 30_000;
const STEAM_WAIT_MS: i64 = 60_000;
/// A PeerParty that exits this soon with an error failed to start the game.
const EARLY_EXIT_MS: i64 = 20_000;
/// The most split-screen copies PeerParty 1.x runs (2.0 runs 16).
const LEGACY_MAX_PLAYERS: i64 = 4;
/// How long a split-screen session gets to close by itself (PeerParty gives its copies 6 s to save) before it is
/// ended.
pub const SPLIT_CLOSE_MS: u64 = 12_000;

/// A PeerParty before 2.0 (`v1.4.0`, `0.9`).
static LEGACY_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^v?[01]\.").expect("static regex"));

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Windows: asks a process to close without forcing it, its windows get a close message.
fn default_close_gently(pid: u32) -> BoxFuture<'static, anyhow::Result<()>> {
    async move {
        let mut command = tokio::process::Command::new("taskkill");
        command
            .args(["/PID", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        // Not started, or ended with an error: either way there is nothing more to ask.
        let _ = command.status().await;
        Ok(())
    }
    .boxed()
}

/// `process.kill(pid, signal)`: a process already gone is ignored.
fn default_signal(pid: u32, signal: &str) {
    #[cfg(unix)]
    {
        let number = match signal {
            "SIGKILL" => libc::SIGKILL,
            "SIGINT" => libc::SIGINT,
            "SIGHUP" => libc::SIGHUP,
            "SIGQUIT" => libc::SIGQUIT,
            _ => libc::SIGTERM,
        };
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: kill(2) takes plain integers and touches no memory of this process.
            unsafe {
                libc::kill(pid, number);
            }
        }
    }
    #[cfg(not(unix))]
    {
        // PORT-NOTE: Node's process.kill ends the process on Windows whatever the signal; `taskkill /F` does the
        // same. Signals are only sent for a Linux PeerParty, so this is reached on Windows only when `platform`
        // is overridden without a `signal` seam.
        let _ = signal;
        let mut command = std::process::Command::new("taskkill");
        command
            .args(["/PID", &pid.to_string(), "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = command.spawn();
    }
}

/// Node's `spawn(file, args, { cwd, env, detached, windowsHide, stdio: ['ignore', 'ignore', fd] })`. Must be called
/// inside a tokio runtime (a task follows the process until it exits).
fn default_spawn(
    file: &str,
    args: &[String],
    options: PeerPartySpawnOptions,
) -> Result<ChildProcess, SpawnError> {
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .current_dir(&options.cwd)
        .env_clear()
        .envs(options.env.iter())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(match options.stderr {
            Some(file) => std::process::Stdio::from(file),
            None => std::process::Stdio::null(),
        })
        .kill_on_drop(false);
    #[cfg(windows)]
    {
        let mut flags = 0;
        // What libuv sets for `detached` (the child gets no console and its own process group).
        if options.detached {
            flags |= DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        }
        if options.windows_hide {
            flags |= CREATE_NO_WINDOW;
        }
        command.creation_flags(flags);
    }
    #[cfg(unix)]
    if options.detached {
        // The child leads its own session (what libuv does for `detached`) and so its own process group: it outlives
        // PlayOut and the terminal PlayOut was started from (as the launcher's spawn_process).
        // SAFETY: the closure runs in the child between fork and exec and only calls setsid(), which is
        // async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    match command.spawn() {
        // PORT-NOTE: `child.unref()` has no counterpart: nothing of a spawned process keeps PlayOut from ending.
        Ok(child) => Ok(ChildProcess::from_tokio(child)),
        Err(err) => Err(SpawnError::from_io(file, &err)),
    }
}

fn default_sleep(ms: u64) -> BoxFuture<'static, ()> {
    tokio::time::sleep(Duration::from_millis(ms)).boxed()
}

/// Every process below `root` in the list (children, their children, …), each once, `root` itself left out.
/// PeerParty on Linux starts each copy in a process group of its own, so the copies are found by parent, not by
/// group.
pub fn descendants_of(list: &[ProcessInfo], root: u32) -> Vec<ProcessInfo> {
    let mut by_parent: HashMap<u32, Vec<&ProcessInfo>> = HashMap::new();
    for p in list {
        if let Some(parent) = p.parent_pid {
            if p.pid != parent {
                by_parent.entry(parent).or_default().push(p);
            }
        }
    }
    let mut out: Vec<ProcessInfo> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([root]);
    let mut queue: VecDeque<u32> = VecDeque::from([root]);
    while let Some(parent) = queue.pop_front() {
        for child in by_parent.get(&parent).map(Vec::as_slice).unwrap_or(&[]) {
            if !seen.insert(child.pid) {
                continue;
            }
            out.push((*child).clone());
            queue.push_back(child.pid);
        }
    }
    out
}

/// One scanned folder as `scan-cache.json` keeps it.
///
/// PORT-NOTE: TS trusted whatever the file held; a missing field reads as its empty value here (an entry without a
/// key is scanned again, as in TS), and an entry that is no object is dropped. An entry refreshed before a start
/// keeps this field order (TS moved `acError` to the end of such an entry).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct CacheEntry {
    #[serde(default)]
    key: String,
    #[serde(default)]
    services: Vec<PeerPartyServiceId>,
    #[serde(default)]
    anti_cheat: Vec<String>,
    #[serde(default)]
    ac_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ac_error: Option<bool>,
    #[serde(default)]
    exe: Option<String>,
    #[serde(default)]
    sdk_complete: bool,
    #[serde(default)]
    at: String,
}

/// `err instanceof Error ? err.message : String(err)`.
fn error_text(err: &anyhow::Error) -> String {
    err.to_string()
}

/// The failure of a scan several callers wait for: each gets the same error.
#[derive(Debug, Clone)]
struct SharedError(Arc<anyhow::Error>);

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedError {}

/// Node's `err.code` ('EPERM', 'ENOENT', ...) of a failure, when it has one. Only the failure itself is asked, never
/// what caused it: a message of ours around a system error ("PeerParty could not be downloaded: …") has no code and is
/// shown as it is.
fn errno_code(err: &anyhow::Error) -> Option<String> {
    let own = err.chain().next()?;
    if let Some(spawn) = own.downcast_ref::<SpawnError>() {
        return Some(spawn.code.clone()).filter(|code| !code.is_empty());
    }
    if let Some(io) = own.downcast_ref::<std::io::Error>() {
        return Some(error_code(io).to_string()).filter(|code| !code.is_empty());
    }
    own.downcast_ref::<SharedError>()
        .and_then(|shared| errno_code(&shared.0))
}

/// Runs `work` to its end, whether or not the caller keeps waiting for the answer.
///
/// PORT-NOTE: a promise went on when nobody awaited it any more; a dropped future stops where it is. A start dropped
/// half way would leave its game "being started" (its last progress never 'done' or 'failed'), and a Close game
/// dropped while the copies save would never end what is left.
async fn to_its_end<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    match crate::main_process::spawn_awaited(work).await {
        Ok(answer) => answer,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => crate::main_process::rethrow(panic),
            // Cancelled: the runtime is shutting down, and nobody is left to answer.
            Err(_) => std::future::pending().await,
        },
    }
}

/// The message shown for a start the system refused (`EPERM`, `EACCES`, `ENOENT`), else None.
fn blocked_by_system(platform: &str, err: &anyhow::Error) -> Option<String> {
    let code = errno_code(err)?;
    if !matches!(code.as_str(), "EPERM" | "EACCES" | "ENOENT") {
        return None;
    }
    let key = if platform == "win32" {
        "mainPeerParty.blockedByWindows"
    } else {
        "mainPeerParty.blockedBySystem"
    };
    Some(t_main(key, Some(&translate_vars! { "code" => code })))
}

/// `new Date().toISOString()`.
fn iso_now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `Date.now()`.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A file's `mtimeMs` as JavaScript prints the number ("0" when there is no file).
fn mtime_text(meta: Option<&std::fs::Metadata>) -> String {
    let ms = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |d| {
            d.as_secs() as f64 * 1000.0 + f64::from(d.subsec_nanos()) / 1e6
        });
    if ms.fract() == 0.0 {
        format!("{}", ms as i64)
    } else {
        format!("{ms}")
    }
}

/// What identifies a scanned folder: its path and change time, and the program's size and change time.
async fn cache_key(install_dir: &str, exe: Option<&str>) -> String {
    let dir = tokio::fs::metadata(install_dir).await.ok();
    let file = match exe.filter(|exe| !exe.is_empty()) {
        Some(exe) => tokio::fs::metadata(exe).await.ok(),
        None => None,
    };
    [
        install_dir.to_string(),
        mtime_text(dir.as_ref()),
        exe.unwrap_or("").to_string(),
        file.as_ref().map_or(0, std::fs::Metadata::len).to_string(),
        mtime_text(file.as_ref()),
    ]
    .join("|")
}

fn probe_of(e: &CacheEntry) -> PeerPartyProbe {
    PeerPartyProbe {
        anti_cheat: e.anti_cheat.clone(),
        anti_cheat_complete: e.ac_complete,
        anti_cheat_error: e.ac_error.filter(|error| *error),
        exe: e.exe.clone(),
        services: e.services.clone(),
        sdk_complete: None,
    }
}

fn offered(v: &PeerPartyVerdict) -> bool {
    v.blocked.is_none() && !v.needs_scan
}

fn progress_of(
    game_id: Option<&str>,
    phase: PeerPartyProgressPhase,
    message: Option<String>,
) -> PeerPartyProgress {
    PeerPartyProgress {
        game_id: game_id.map(str::to_string),
        mode: None,
        phase,
        percent: None,
        bytes_done: None,
        bytes_total: None,
        message,
    }
}

fn ended(p: &PeerPartyProgress) -> bool {
    matches!(
        p.phase,
        PeerPartyProgressPhase::Done | PeerPartyProgressPhase::Failed
    )
}

fn failed(message: impl Into<String>) -> LaunchResult {
    LaunchResult {
        ok: false,
        error: Some(LaunchError {
            kind: LaunchErrorKind::Failed,
            message: message.into(),
            emulator_id: None,
            core_file: None,
        }),
        started_at: None,
    }
}

fn normal(notice: Option<String>) -> OfflinePlayOutcome {
    OfflinePlayOutcome::Normal { notice }
}

fn refused(message: impl Into<String>) -> OfflinePlayOutcome {
    OfflinePlayOutcome::Failed {
        result: failed(message),
    }
}

fn starts_normally(game: &Game, reason: &str) -> String {
    t_main(
        "mainPeerParty.offline.startedNormally",
        Some(&translate_vars! { "title" => game.title.clone(), "reason" => reason.to_string() }),
    )
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `process.env`.
fn process_env() -> ProcessEnv {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

// ---------------------------------------------------------------------------
// The service
// ---------------------------------------------------------------------------

type ScanFuture = Shared<BoxFuture<'static, Result<CacheEntry, SharedError>>>;
type ProgressFn = Arc<dyn Fn(PeerPartyProgress) + Send + Sync>;

struct Current {
    session: PeerPartySession,
    game: Game,
    child: ChildProcess,
}

/// Offline Mode's PeerParty as last read from its folder (`OfflineModeStatus` without `progress` and `error`).
#[derive(Debug, Clone, Default)]
struct OfflineInfo {
    installed: bool,
    name: Option<String>,
    commit: Option<String>,
    checked_at: Option<String>,
}

struct State {
    current: Option<Current>,
    progress: IndexMap<String, PeerPartyProgress>,
    installed_version: Option<String>,
    /// The game being started through PeerParty now: one start at a time, for every game.
    starting: Option<Game>,
    /// Offline Mode's PeerParty as last read from its folder, a download or check running, the last failure.
    offline_info: OfflineInfo,
    offline_progress: Option<PeerPartyProgress>,
    offline_error: Option<String>,
    /// A Play waiting for Offline Mode's PeerParty to download: its game gets the download's progress too.
    offline_waiter: Option<String>,
    cache: IndexMap<String, CacheEntry>,
    save_timer: Option<tokio::task::JoinHandle<()>>,
    /// One scan at a time; a game asked for again while queued shares the queued scan.
    queue: Shared<BoxFuture<'static, ()>>,
    scanning: HashMap<String, ScanFuture>,
    /// The background check of unscanned folders, while it runs.
    sweep: bool,
    /// The list was asked for again while a sweep ran (a game installed meanwhile): look again when it ends.
    sweep_again: bool,
}

struct Inner {
    deps: PeerPartyServiceDeps,
    log: Logger,
    events: EventBus,
    root: PathBuf,
    platform: String,
    exe_path: PathBuf,
    /// Process names a PeerParty of ours may run under (the AppImage's own name, or its program inside).
    process_names: HashSet<String>,
    // Offline Mode's own PeerParty (offline_release.rs), its portable data and logs: apart from the LAN copy's.
    offline_root: PathBuf,
    offline_exe_paths: Vec<String>,
    offline_data_dir: PathBuf,
    offline_logs_dir: PathBuf,
    data_dir: PathBuf,
    logs_dir: PathBuf,
    cache_file: PathBuf,
    fs_io: Arc<dyn FsIo>,
    exe_io: Arc<dyn ExeIo>,
    spawn: SpawnFn,
    sleep: SleepFn,
    close_gently: CloseGentlyFn,
    signal: SignalFn,
    disposed: AtomicBool,
    cache_loaded: tokio::sync::OnceCell<()>,
    state: Mutex<State>,
}

/// PeerParty for the rest of PlayOut: see the module's description.
pub struct PeerPartyService {
    inner: Arc<Inner>,
}

pub fn create_peer_party_service(deps: PeerPartyServiceDeps) -> PeerPartyService {
    let root = deps.user_data.join(PEERPARTY_FOLDER);
    let platform = deps
        .platform
        .clone()
        .unwrap_or_else(|| node_platform().to_string());
    let asset_name = siblings::asset_name(&platform);
    let exe_path = root.join(&asset_name);
    let process_names: HashSet<String> = [
        asset_name.as_str(),
        if platform == "linux" { "peerparty" } else { "" },
    ]
    .into_iter()
    .filter(|name| !name.is_empty())
    .map(str::to_lowercase)
    .collect();
    let offline_root = deps.user_data.join(PEERPARTY_OFFLINE_FOLDER);
    let offline_exe_paths: Vec<String> = siblings::offline_program_names(&platform)
        .iter()
        .map(|file| path_text(&offline_root.join(file)).to_lowercase())
        .collect();
    let io = deps.io.clone().unwrap_or_default();
    let inner = Inner {
        log: deps.log.clone(),
        events: deps.events.clone(),
        offline_data_dir: offline_root.join(DATA_DIR_NAME),
        offline_logs_dir: offline_root.join("logs"),
        offline_exe_paths,
        offline_root,
        data_dir: root.join(DATA_DIR_NAME),
        logs_dir: root.join("logs"),
        cache_file: root.join("scan-cache.json"),
        exe_path,
        process_names,
        platform,
        root,
        fs_io: io.fs.unwrap_or_else(siblings::default_fs_io),
        exe_io: io.exe.unwrap_or_else(siblings::default_exe_io),
        spawn: deps
            .spawn
            .clone()
            .unwrap_or_else(|| Arc::new(default_spawn)),
        sleep: deps
            .sleep
            .clone()
            .unwrap_or_else(|| Arc::new(default_sleep)),
        close_gently: deps
            .close_gently
            .clone()
            .unwrap_or_else(|| Arc::new(default_close_gently)),
        signal: deps
            .signal
            .clone()
            .unwrap_or_else(|| Arc::new(default_signal)),
        disposed: AtomicBool::new(false),
        cache_loaded: tokio::sync::OnceCell::new(),
        state: Mutex::new(State {
            current: None,
            progress: IndexMap::new(),
            installed_version: None,
            starting: None,
            offline_info: OfflineInfo::default(),
            offline_progress: None,
            offline_error: None,
            offline_waiter: None,
            cache: IndexMap::new(),
            save_timer: None,
            queue: futures::future::ready(()).boxed().shared(),
            scanning: HashMap::new(),
            sweep: false,
            sweep_again: false,
        }),
        deps,
    };
    PeerPartyService {
        inner: Arc::new(inner),
    }
}

impl PeerPartyService {
    /// What the game page shows for PeerParty. `start_scan` (default true): an unscanned folder is scanned in the
    /// background, and the answer is sent as 'peerparty:status'.
    pub async fn status(&self, game_id: &str, start_scan: Option<bool>) -> PeerPartyStatus {
        self.inner.status(game_id, start_scan.unwrap_or(true)).await
    }

    /// Start the game through PeerParty: LAN play (the default) or split-screen with one player per controller.
    pub async fn play(&self, game_id: &str, options: Option<PeerPartyPlayOptions>) -> LaunchResult {
        let inner = Arc::clone(&self.inner);
        let game_id = game_id.to_string();
        to_its_end(async move { inner.play(&game_id, options).await }).await
    }

    /// The overlay's Close game for a split-screen session of `game_id`: PeerParty's window is asked to close (it
    /// gives every copy a few seconds to save), and the launcher ends whatever is left after that. None when no
    /// split-screen session of the game runs (the launcher's own stop applies).
    ///
    /// PORT-NOTE: TS answered `Promise<boolean> | null` at once; here the "no split-screen session" answer is the
    /// `None` of the awaited value.
    pub async fn stop(&self, game_id: &str) -> Option<bool> {
        let inner = Arc::clone(&self.inner);
        let game_id = game_id.to_string();
        to_its_end(async move { inner.stop(&game_id).await }).await
    }

    /// Filters > L.A.N. Party: the games offered PeerParty now; starts a background check of unscanned folders.
    pub async fn compatible(&self) -> PeerPartyCompatible {
        self.inner.compatible().await
    }

    pub fn session(&self) -> Option<PeerPartySession> {
        self.inner.current_session()
    }

    /// Play with Offline Mode on: starts the game through Offline Mode's PeerParty (downloaded first when it is not
    /// there), or answers that the launcher should start it normally (anti-cheat, an unknown answer, no program,
    /// another PeerParty running …), with a notice saying why when the user should know.
    pub async fn play_offline(
        &self,
        game_id: &str,
        options: Option<PlayOfflineOptions>,
    ) -> OfflinePlayOutcome {
        let inner = Arc::clone(&self.inner);
        let game_id = game_id.to_string();
        let options = options.unwrap_or_default();
        to_its_end(async move { inner.play_offline(&game_id, options).await }).await
    }

    /// Offline Mode's PeerParty: downloaded or not, a download running, the last failure.
    pub async fn offline_status(&self) -> OfflineModeStatus {
        self.inner.offline_status().await
    }

    /// Downloads Offline Mode's PeerParty, or looks for a newer nightly build (at most daily unless `force`); every
    /// step is sent as 'peerparty:offline'. A newer build waits while a PeerParty of ours runs.
    ///
    /// PORT-NOTE: a failed download is part of the answer (`error`), as in TS; the `Result` is what the callers in
    /// main_process expect and is always `Ok`.
    pub async fn refresh_offline(
        &self,
        options: Option<RefreshOfflineOptions>,
    ) -> anyhow::Result<OfflineModeStatus> {
        let inner = Arc::clone(&self.inner);
        let options = options.unwrap_or_default();
        Ok(to_its_end(async move { inner.refresh_offline(options).await }).await)
    }

    pub fn dispose(&self) {
        self.inner.dispose();
    }
}

/// Clears `starting` when a start ends, however it ends (TS: the `finally` of play and play_offline).
struct StartingGuard(Arc<Inner>);

impl Drop for StartingGuard {
    fn drop(&mut self) {
        self.0.state.lock().starting = None;
    }
}

/// What spawn_tracked is given.
struct SpawnTracked<'a> {
    game: &'a Game,
    game_exe: String,
    cmd: PeerPartyCommand,
    mode: PeerPartySessionMode,
    option_id: String,
    logs_dir: &'a Path,
    reason: &'a str,
    /// The log line of a start, given the pid as text ("undefined" when the system gave none).
    describe: &'a (dyn Fn(&str) -> String + Send + Sync),
    players: Option<i64>,
}

impl Inner {
    fn disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    fn offline_on(&self) -> bool {
        self.deps.offline_mode.as_ref().is_some_and(|on| on())
    }

    fn view(&self, id: &str) -> Option<Game> {
        self.deps
            .library
            .get_game_view(id)
            .or_else(|| self.deps.library.get_game(id))
    }

    async fn processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        (self.deps.processes)().await
    }

    async fn sleep(&self, ms: u64) {
        (self.sleep)(ms).await;
    }

    fn emit_session(&self, session: Option<PeerPartySession>) {
        self.events
            .emit(PlayOutEvent::PeerpartySession(PeerpartySessionPayload {
                session,
            }));
    }

    /// Ends the session whose PeerParty has exited.
    ///
    /// PORT-NOTE: Node ran the `'exit'` handler the moment the process ended, so `current` was never stale. Here a
    /// task waits for the exit (spawn_tracked), and every read of `current` first drops a session whose process is
    /// already gone, so the answers are the same whichever comes first.
    fn reap(&self) {
        let gone = {
            let mut st = self.state.lock();
            if st.current.as_ref().is_some_and(|c| c.child.has_exited()) {
                st.current.take()
            } else {
                None
            }
        };
        if gone.is_some() && !self.disposed() {
            self.emit_session(None);
        }
    }

    /// The `'exit'` handler's first part: the session of `child` is over.
    fn clear_current(&self, child: &ChildProcess) {
        let cleared = {
            let mut st = self.state.lock();
            if st.current.as_ref().is_some_and(|c| c.child.same(child)) {
                st.current = None;
                true
            } else {
                false
            }
        };
        if cleared && !self.disposed() {
            self.emit_session(None);
        }
    }

    /// The running session: (session, game, PeerParty's process).
    fn current(&self) -> Option<(PeerPartySession, Game, ChildProcess)> {
        self.reap();
        let st = self.state.lock();
        st.current
            .as_ref()
            .map(|c| (c.session.clone(), c.game.clone(), c.child.clone()))
    }

    fn current_session(&self) -> Option<PeerPartySession> {
        self.current().map(|(session, _, _)| session)
    }

    // --- the scan cache --------------------------------------------------------------------------------------

    async fn load_cache(&self) {
        self.cache_loaded
            .get_or_init(|| async {
                // No cache yet, or one that cannot be read: start empty.
                if let Ok(bytes) = tokio::fs::read(&self.cache_file).await {
                    let text = String::from_utf8_lossy(&bytes);
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        let current_version = value.get("v").and_then(serde_json::Value::as_f64)
                            == Some(SCAN_VERSION as f64);
                        let entries = value.get("entries").and_then(serde_json::Value::as_object);
                        if let (true, Some(entries)) = (current_version, entries) {
                            let mut st = self.state.lock();
                            for (id, entry) in entries {
                                if let Ok(entry) =
                                    serde_json::from_value::<CacheEntry>(entry.clone())
                                {
                                    st.cache.insert(id.clone(), entry);
                                }
                            }
                        }
                    }
                }
                let tag = siblings::installed_tag(&self.root).await;
                self.state.lock().installed_version = tag;
            })
            .await;
    }

    fn cache_text(cache: &IndexMap<String, CacheEntry>) -> String {
        #[derive(Serialize)]
        struct CacheFile<'a> {
            v: i64,
            entries: &'a IndexMap<String, CacheEntry>,
        }
        serde_json::to_string(&CacheFile {
            v: SCAN_VERSION,
            entries: cache,
        })
        .unwrap_or_else(|_| format!("{{\"v\":{SCAN_VERSION},\"entries\":{{}}}}"))
    }

    fn save_cache(self: &Arc<Self>) {
        let mut st = self.state.lock();
        if st.save_timer.is_some() || self.disposed() {
            return;
        }
        let inner = Arc::clone(self);
        st.save_timer = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1000)).await;
            let text = {
                let mut st = inner.state.lock();
                st.save_timer = None;
                Self::cache_text(&st.cache)
            };
            let saved = async {
                tokio::fs::create_dir_all(&inner.root).await?;
                tokio::fs::write(&inner.cache_file, text).await
            }
            .await;
            if let Err(err) = saved {
                inner
                    .log
                    .warn(format!("PeerParty: scan cache not saved: {err}"));
            }
        }));
    }

    // --- the folder scan -------------------------------------------------------------------------------------

    async fn resolve_exe(&self, game: &Game) -> Option<String> {
        siblings::resolve_exe(game, &self.exe_io)
            .await
            .filter(|exe| !exe.is_empty())
    }

    async fn real_anti_cheat_probe(&self, game: &Game) -> AntiCheatProbe {
        let install_dir = game.install_dir.clone().unwrap_or_default();
        match siblings::anti_cheat_scan(&install_dir, &self.fs_io).await {
            Ok((names, complete)) => AntiCheatProbe {
                anti_cheat: names,
                anti_cheat_complete: complete,
                anti_cheat_error: None,
            },
            Err(err) => {
                if !siblings::is_anti_cheat_scan_error(&err) {
                    self.log.warn(format!(
                        "PeerParty: anti-cheat scan of {install_dir}: {}",
                        error_text(&err)
                    ));
                }
                AntiCheatProbe {
                    anti_cheat: Vec::new(),
                    anti_cheat_complete: false,
                    anti_cheat_error: Some(true),
                }
            }
        }
    }

    async fn anti_cheat_probe(&self, game: &Game) -> anyhow::Result<AntiCheatProbe> {
        if let Some(probe) = &self.deps.probe_anti_cheat {
            return probe(game).await;
        }
        if let Some(probe) = &self.deps.probe {
            let p = probe(game).await?;
            return Ok(AntiCheatProbe {
                anti_cheat: p.anti_cheat,
                anti_cheat_complete: p.anti_cheat_complete,
                anti_cheat_error: p.anti_cheat_error,
            });
        }
        Ok(self.real_anti_cheat_probe(game).await)
    }

    async fn real_probe(&self, game: &Game) -> anyhow::Result<PeerPartyProbe> {
        let install_dir = game.install_dir.clone().unwrap_or_default();
        let exe = self.resolve_exe(game).await;
        let ac = self.anti_cheat_probe(game).await?;
        let (services, complete) =
            siblings::network_services(&install_dir, exe.as_deref(), game, &self.fs_io, &self.log)
                .await;
        Ok(PeerPartyProbe {
            anti_cheat: ac.anti_cheat,
            anti_cheat_complete: ac.anti_cheat_complete,
            anti_cheat_error: ac.anti_cheat_error,
            exe,
            services,
            sdk_complete: Some(complete),
        })
    }

    async fn scan_work(self: &Arc<Self>, game: &Game) -> anyhow::Result<CacheEntry> {
        let p = match &self.deps.probe {
            Some(probe) => probe(game).await?,
            None => self.real_probe(game).await?,
        };
        let entry = CacheEntry {
            key: cache_key(game.install_dir.as_deref().unwrap_or(""), p.exe.as_deref()).await,
            services: p.services,
            anti_cheat: p.anti_cheat,
            ac_complete: p.anti_cheat_complete,
            ac_error: p.anti_cheat_error.filter(|error| *error),
            exe: p.exe,
            sdk_complete: p.sdk_complete.unwrap_or(true),
            at: iso_now(),
        };
        self.state
            .lock()
            .cache
            .insert(game.id.clone(), entry.clone());
        self.save_cache();
        Ok(entry)
    }

    /// One scan at a time; a game asked for again while queued shares the queued scan.
    fn scan(self: &Arc<Self>, game: &Game) -> ScanFuture {
        let mut st = self.state.lock();
        if let Some(running) = st.scanning.get(&game.id) {
            return running.clone();
        }
        let before = st.queue.clone();
        let inner = Arc::clone(self);
        let scanned = game.clone();
        // A task of its own: the scan runs whether or not anyone still waits for it.
        let work = crate::main_process::spawn_awaited(async move {
            before.await;
            // A long scan is only logged: the game page shows "checking" until the real answer is sent.
            let timer = {
                let log = inner.log.clone();
                let dir = scanned.install_dir.clone().unwrap_or_default();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(SCAN_SLOW_MS)).await;
                    log.info(format!("PeerParty: scanning {dir} takes long"));
                })
            };
            let result = crate::main_process::caught(inner.scan_work(&scanned)).await;
            timer.abort();
            inner.state.lock().scanning.remove(&scanned.id);
            result.map_err(|err| SharedError(Arc::new(err)))
        });
        let done: ScanFuture = async move {
            match work.await {
                Ok(result) => result,
                Err(err) => Err(SharedError(Arc::new(anyhow::anyhow!("{err}")))),
            }
        }
        .boxed()
        .shared();
        st.queue = done.clone().map(|_| ()).boxed().shared();
        st.scanning.insert(game.id.clone(), done.clone());
        done
    }

    async fn scan_entry(self: &Arc<Self>, game: &Game) -> anyhow::Result<CacheEntry> {
        let scan = self.scan(game);
        scan.await.map_err(anyhow::Error::new)
    }

    // --- status ----------------------------------------------------------------------------------------------

    fn busy_progress(st: &State, game_id: &str) -> Option<PeerPartyProgress> {
        if let Some(mine) = st.progress.get(game_id).filter(|p| !ended(p)) {
            return Some(mine.clone());
        }
        st.progress
            .values()
            .find(|p| p.game_id.is_none() && !ended(p))
            .cloned()
    }

    fn to_status(
        &self,
        game_id: &str,
        verdict: PeerPartyVerdict,
        checking: bool,
        offline: Option<PeerPartyStatusOffline>,
    ) -> PeerPartyStatus {
        self.reap();
        let st = self.state.lock();
        PeerPartyStatus {
            game_id: game_id.to_string(),
            supported: !checking && verdict.blocked.is_none() && !verdict.needs_scan,
            checking,
            services: verdict.services,
            blocked: verdict.blocked,
            reason: verdict.reason,
            anti_cheat: verdict.anti_cheat,
            exe: verdict.exe,
            installed_version: st.installed_version.clone(),
            busy: Self::busy_progress(&st, game_id),
            running: st
                .current
                .as_ref()
                .is_some_and(|c| c.session.game_id == game_id),
            offline,
        }
    }

    /// PORT-NOTE: boxed, since status starts the scan whose end calls this, which calls status again. TS caught a
    /// failing status here and logged it; status cannot fail in the port.
    fn emit_status(self: &Arc<Self>, game_id: String) -> BoxFuture<'static, ()> {
        let inner = Arc::clone(self);
        async move {
            if inner.disposed() {
                return;
            }
            let status = inner.status(&game_id, false).await;
            inner.events.emit(PlayOutEvent::PeerpartyStatus(status));
        }
        .boxed()
    }

    /// The cached verdict when its key still holds, else None.
    async fn cached_verdict(
        &self,
        game: &Game,
        purpose: EligibilityPurpose,
    ) -> Option<PeerPartyVerdict> {
        let entry = self.state.lock().cache.get(&game.id).cloned()?;
        if entry.key.is_empty() {
            return None;
        }
        let key = cache_key(
            game.install_dir.as_deref().unwrap_or(""),
            entry.exe.as_deref(),
        )
        .await;
        if key != entry.key {
            return None;
        }
        Some(peer_party_eligibility(
            game,
            Some(&probe_of(&entry)),
            Some(purpose),
        ))
    }

    /// The program Offline Mode starts for the launch option Play uses: the verdict's for the game's own launch, else
    /// the option's own program when PeerParty can start it (inside the game folder, an .exe), else None.
    /// resolve_peer_party_exe falls back to the folder's main program; that other program must never start in place
    /// of the one picked.
    async fn offline_program(
        &self,
        run: &Game,
        option_id: &str,
        verdict_exe: Option<String>,
    ) -> Option<String> {
        if option_id == DEFAULT_OPTION_ID {
            return verdict_exe;
        }
        let own = match &run.launch {
            LaunchSpec::Exec { file, .. } => Some(file.clone()),
            _ => run.exe_path.clone(),
        }
        .filter(|own| !own.is_empty())?;
        let dir = run.install_dir.clone().filter(|dir| !dir.is_empty())?;
        let exe = self.resolve_exe(run).await?;
        let full = if Path::new(&own).is_absolute() {
            resolve(&own)
        } else {
            resolve(Path::new(&dir).join(&own))
        };
        (path_text(&resolve(&exe)).to_lowercase() == path_text(&full).to_lowercase()).then_some(exe)
    }

    /// A "through Offline Mode" status checked against what Play does now (see play_offline).
    async fn offline_now(
        &self,
        game: &Game,
        offline: PeerPartyStatusOffline,
    ) -> Option<PeerPartyStatusOffline> {
        let no = |reason: String| {
            Some(PeerPartyStatusOffline {
                through: false,
                checking: false,
                reason: Some(reason),
            })
        };
        if let Some((session, _, _)) = self.current() {
            if session.game_id != game.id {
                return no(t_main(
                    "mainPeerParty.offline.alreadyRunningOther",
                    Some(&translate_vars! { "title" => session.title }),
                ));
            }
        }
        // A tool starts as a tool, with no notice (as play_offline).
        let chosen = chosen_option(game, &ChosenOptionOptions::default())
            .ok()
            .filter(|chosen| chosen.is_play)?;
        if chosen.id == DEFAULT_OPTION_ID {
            return Some(offline);
        }
        let run = game_with_option(game, &chosen, LaunchContext { streamed: true });
        if self.offline_program(&run, &chosen.id, None).await.is_some() {
            Some(offline)
        } else {
            no(t_main("mainPeerParty.blocked.noExe", None))
        }
    }

    async fn status(self: &Arc<Self>, game_id: &str, start_scan: bool) -> PeerPartyStatus {
        self.load_cache().await;
        let Some(game) = self.view(game_id) else {
            return self.to_status(
                game_id,
                PeerPartyVerdict {
                    blocked: Some(PeerPartyBlock::NotInstalled),
                    reason: Some(t_main("mainPeerParty.notInLibrary", None)),
                    services: Vec::new(),
                    anti_cheat: Vec::new(),
                    exe: None,
                    needs_scan: false,
                },
                false,
                None,
            );
        };
        let mut need_scan = false;
        let first = peer_party_eligibility(&game, None, None);
        let (verdict, checking) = if !first.needs_scan {
            (first, false)
        } else if let Some(cached) = self.cached_verdict(&game, EligibilityPurpose::Lan).await {
            (cached, false)
        } else {
            need_scan = true;
            (first, true)
        };
        // Offline Mode: whether Play starts the game through it (a game without multiplayer is scanned too).
        let mut offline: Option<PeerPartyStatusOffline> = None;
        if self.offline_on() {
            let quick = peer_party_eligibility(&game, None, Some(EligibilityPurpose::Offline));
            if offline_falls_through(quick.blocked) {
                offline = None;
            } else if !quick.needs_scan {
                offline = Some(PeerPartyStatusOffline {
                    through: false,
                    checking: false,
                    reason: quick.reason,
                });
            } else if let Some(cached) = self
                .cached_verdict(&game, EligibilityPurpose::Offline)
                .await
            {
                offline = Some(PeerPartyStatusOffline {
                    through: cached.blocked.is_none(),
                    checking: false,
                    reason: cached.reason,
                });
            } else {
                offline = Some(PeerPartyStatusOffline {
                    through: false,
                    checking: true,
                    reason: None,
                });
                need_scan = true;
            }
            // What Play would really do now (as play_offline): another PeerParty running, or the remembered launch
            // option.
            if let Some(through) = offline.clone().filter(|o| o.through) {
                offline = self.offline_now(&game, through).await;
            }
        }
        if need_scan && start_scan {
            let scan = self.scan(&game);
            let inner = Arc::clone(self);
            let game_id = game_id.to_string();
            let title = game.title.clone();
            tokio::spawn(crate::main_process::log_panic(
                self.log.clone(),
                async move {
                    match scan.await {
                        Ok(_) => inner.emit_status(game_id).await,
                        Err(err) => inner.log.warn(format!("PeerParty: scan of {title}: {err}")),
                    }
                },
            ));
        }
        self.to_status(game_id, verdict, checking, offline)
    }

    /// The verdict for a start: scans the folder now when no valid answer is cached. With a cached answer the folder
    /// is still checked for anti-cheat again, since an update can add anti-cheat in a subfolder without changing the
    /// key.
    async fn verdict_for_play(
        self: &Arc<Self>,
        game: &Game,
        purpose: EligibilityPurpose,
    ) -> anyhow::Result<PeerPartyVerdict> {
        self.load_cache().await;
        let first = peer_party_eligibility(game, None, Some(purpose));
        if !first.needs_scan {
            return Ok(first);
        }
        let entry = self.state.lock().cache.get(&game.id).cloned();
        let cached = self.cached_verdict(game, purpose).await;
        let Some(entry) = entry.filter(|_| cached.is_some()) else {
            let scanned = self.scan_entry(game).await?;
            return Ok(peer_party_eligibility(
                game,
                Some(&probe_of(&scanned)),
                Some(purpose),
            ));
        };
        let ac = self.anti_cheat_probe(game).await?;
        let fresh = CacheEntry {
            anti_cheat: ac.anti_cheat,
            ac_complete: ac.anti_cheat_complete,
            ac_error: ac.anti_cheat_error.filter(|error| *error),
            at: iso_now(),
            ..entry.clone()
        };
        // PORT-NOTE: TS compared the entry by identity (not replaced by a scan meanwhile); equal content is the
        // same test here.
        let unchanged = {
            let mut st = self.state.lock();
            if st.cache.get(&game.id) == Some(&entry) {
                st.cache.insert(game.id.clone(), fresh.clone());
                true
            } else {
                false
            }
        };
        if unchanged {
            self.save_cache();
        }
        Ok(peer_party_eligibility(
            game,
            Some(&probe_of(&fresh)),
            Some(purpose),
        ))
    }

    /// The verdict known without a new scan (the quick checks, else a cached scan), or None when a scan is needed.
    async fn known_verdict(&self, game: &Game) -> Option<PeerPartyVerdict> {
        let first = peer_party_eligibility(game, None, None);
        if !first.needs_scan {
            return Some(first);
        }
        self.cached_verdict(game, EligibilityPurpose::Lan).await
    }

    // --- Filters > L.A.N. Party ------------------------------------------------------------------------------

    async fn compatible_now(&self) -> (Vec<String>, Vec<Game>) {
        self.load_cache().await;
        let mut ids: Vec<String> = Vec::new();
        let mut unscanned: Vec<Game> = Vec::new();
        for raw in self.deps.library.games() {
            let game = self.view(&raw.id).unwrap_or(raw);
            match self.known_verdict(&game).await {
                None => unscanned.push(game),
                Some(verdict) if offered(&verdict) => ids.push(game.id.clone()),
                Some(_) => {}
            }
        }
        (ids, unscanned)
    }

    /// Scans the folders never scanned (or changed since), one game at a time: each scan waits for the one before
    /// it, so a start pressed meanwhile (verdict_for_play) waits for one scan at most, never the whole sweep.
    fn start_sweep(self: &Arc<Self>, games: Vec<Game>) {
        if self.disposed() {
            return;
        }
        {
            let mut st = self.state.lock();
            if st.sweep {
                st.sweep_again = true;
                return;
            }
            st.sweep = true;
        }
        let inner = Arc::clone(self);
        tokio::spawn(crate::main_process::log_panic(
            self.log.clone(),
            async move {
                // `(async () => { ... })().finally(...)`: the sweep is over however it ended, or none would start again.
                let sweep = async {
                    for game in games {
                        if inner.disposed() {
                            break;
                        }
                        // Asked again: the game may have been uninstalled or rescanned (a game page opened) meanwhile.
                        let Some(now) = inner.view(&game.id) else {
                            continue;
                        };
                        if inner.known_verdict(&now).await.is_some() {
                            continue;
                        }
                        if let Err(err) = crate::main_process::caught(inner.scan_entry(&now)).await
                        {
                            inner.log.warn(format!(
                                "PeerParty: scan of {}: {}",
                                now.title,
                                error_text(&err)
                            ));
                            continue;
                        }
                        inner.emit_status(now.id.clone()).await;
                    }
                };
                crate::main_process::log_panic(inner.log.clone(), sweep).await;
                // Asked again during the sweep (a game installed meanwhile): games still unscanned get a sweep of their
                // own, which reports when it ends; otherwise the list is sent now. Read as the sweep ends, in one step, so
                // no question asked in between is taken for one of the next sweep.
                let again = {
                    let mut st = inner.state.lock();
                    st.sweep = false;
                    std::mem::take(&mut st.sweep_again)
                };
                if inner.disposed() {
                    return;
                }
                let answer = if again {
                    inner.compatible_boxed().await
                } else {
                    let (ids, _) = inner.compatible_now().await;
                    PeerPartyCompatible {
                        ids,
                        scanning: false,
                    }
                };
                if !answer.scanning && !inner.disposed() {
                    inner
                        .events
                        .emit(PlayOutEvent::PeerpartyCompatible(PeerPartyCompatible {
                            ids: answer.ids,
                            scanning: false,
                        }));
                }
            },
        ));
    }

    async fn compatible(self: &Arc<Self>) -> PeerPartyCompatible {
        let (ids, unscanned) = self.compatible_now().await;
        if !unscanned.is_empty() {
            self.start_sweep(unscanned);
        }
        PeerPartyCompatible {
            ids,
            scanning: self.state.lock().sweep,
        }
    }

    /// [`Inner::compatible`] for the sweep it starts, which asks again when it ends.
    fn compatible_boxed(self: &Arc<Self>) -> BoxFuture<'static, PeerPartyCompatible> {
        let inner = Arc::clone(self);
        async move { inner.compatible().await }.boxed()
    }

    // --- starting a game -------------------------------------------------------------------------------------

    fn set_progress_all(&self, p: PeerPartyProgress) {
        self.state
            .lock()
            .progress
            .insert(p.game_id.clone().unwrap_or_default(), p.clone());
        if !self.disposed() {
            self.events.emit(PlayOutEvent::PeerpartyProgress(p));
        }
    }

    /// Whether a PeerParty of ours runs that this PlayOut did not start (one left running when PlayOut was
    /// restarted); None when the process list could not be read. A peerparty.exe whose path the list does not give
    /// counts as ours.
    async fn stray_peer_party(&self) -> Option<bool> {
        let list = self.processes().await.ok()?;
        let ours = path_text(&self.exe_path).to_lowercase();
        let current_pid = self.current().and_then(|(_, _, child)| child.pid());
        // An AppImage runs from a mount of its own (/tmp/.mount_…), so on Linux its name counts even with a path.
        // Offline Mode's PeerParty is ours too (its launcher and, on Linux, the Windows build beside it).
        let found = list.iter().any(|p| {
            if Some(p.pid) == current_pid {
                return false;
            }
            let named = || self.process_names.contains(&p.name.to_lowercase());
            match p.path.as_deref().filter(|path| !path.is_empty()) {
                Some(path) => {
                    let path = path.to_lowercase();
                    path == ours
                        || self.offline_exe_paths.contains(&path)
                        || (self.platform == "linux" && named())
                }
                None => named(),
            }
        });
        Some(found)
    }

    async fn busy(&self) -> bool {
        if self.current().is_some() {
            return true;
        }
        // Unknown: assume one runs, so neither the exe nor its settings are replaced under it.
        self.stray_peer_party().await.unwrap_or(true)
    }

    fn busy_fn(self: &Arc<Self>) -> Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync> {
        let inner = Arc::clone(self);
        Arc::new(move || {
            let inner = Arc::clone(&inner);
            async move { inner.busy().await }.boxed()
        })
    }

    async fn steam_runs(&self, steam_name: &str) -> bool {
        self.processes()
            .await
            .unwrap_or_default()
            .iter()
            .any(|p| p.name.to_lowercase() == steam_name)
    }

    async fn ensure_steam(&self, game: &Game) {
        if game.source != SourceId::Steam {
            return;
        }
        let steam_name = if self.platform == "win32" {
            "steam.exe"
        } else {
            "steam"
        };
        if self.steam_runs(steam_name).await {
            return;
        }
        self.log
            .info(format!("PeerParty: starting Steam before {}", game.title));
        if let Err(err) = (self.deps.open_external)("steam://open/main").await {
            self.log.warn(format!("Steam: {}", error_text(&err)));
        }
        let deadline = now_ms() + STEAM_WAIT_MS;
        while now_ms() < deadline {
            self.sleep(1000).await;
            if self.steam_runs(steam_name).await {
                self.sleep(3000).await;
                return;
            }
        }
        self.log
            .warn("PeerParty: Steam did not start in time; starting the game anyway");
    }

    fn launch_blocked(&self, game: &Game) -> Option<String> {
        self.deps
            .launch_blocked
            .as_ref()
            .and_then(|blocked| blocked(game))
            .filter(|reason| !reason.is_empty())
    }

    async fn play(
        self: &Arc<Self>,
        game_id: &str,
        options: Option<PeerPartyPlayOptions>,
    ) -> LaunchResult {
        let Some(game) = self.view(game_id) else {
            return failed(t_main("mainPeerParty.notInLibrary", None));
        };
        if let Some((session, _, _)) = self.current() {
            return failed(t_main(
                "mainPeerParty.alreadyRunning",
                Some(&translate_vars! { "title" => session.title }),
            ));
        }
        {
            // One start at a time for every game: two would download PeerParty at once and both start a game.
            let mut st = self.state.lock();
            if let Some(starting) = &st.starting {
                return failed(t_main(
                    "mainPeerParty.alreadyStarting",
                    Some(&translate_vars! { "title" => starting.title.clone() }),
                ));
            }
            let mine = Self::busy_progress(&st, game_id)
                .is_some_and(|p| p.game_id.as_deref() == Some(game_id));
            if mine {
                return failed(t_main(
                    "mainPeerParty.alreadyStartingThis",
                    Some(&translate_vars! { "title" => game.title.clone() }),
                ));
            }
            st.starting = Some(game.clone());
        }
        let _starting = StartingGuard(Arc::clone(self));
        let mode = options.as_ref().map_or(PeerPartyMode::Lan, |o| o.mode);
        let pads = options.as_ref().and_then(|o| o.pads).unwrap_or(0);
        self.start(&game, mode, pads).await
    }

    async fn start(self: &Arc<Self>, game: &Game, mode: PeerPartyMode, pads: i64) -> LaunchResult {
        let game_id = game.id.clone();
        let set_progress: ProgressFn = {
            let inner = Arc::clone(self);
            let game_id = game_id.clone();
            Arc::new(move |mut p: PeerPartyProgress| {
                if p.game_id.as_deref() == Some(game_id.as_str()) {
                    p.mode = Some(mode.into());
                }
                inner.set_progress_all(p);
            })
        };
        set_progress(progress_of(
            Some(&game_id),
            PeerPartyProgressPhase::Checking,
            Some(t_main("mainPeerParty.checking", None)),
        ));
        match self.start_now(game, mode, pads, &set_progress).await {
            Ok(result) => result,
            Err(err) => {
                let message = error_text(&err);
                let shown =
                    blocked_by_system(&self.platform, &err).unwrap_or_else(|| message.clone());
                self.log
                    .warn(format!("PeerParty: {}: {message}", game.title));
                set_progress(progress_of(
                    Some(&game_id),
                    PeerPartyProgressPhase::Failed,
                    Some(shown.clone()),
                ));
                failed(shown)
            }
        }
    }

    /// The body of [`Inner::start`]'s `try`.
    async fn start_now(
        self: &Arc<Self>,
        game: &Game,
        mode: PeerPartyMode,
        pads: i64,
        set_progress: &ProgressFn,
    ) -> anyhow::Result<LaunchResult> {
        let game_id = game.id.clone();
        // Split-screen: one player per controller (2 at least, the game's maximum at most), decided now.
        let mut split: Option<BuildPeerPartyCommandSplit> =
            (mode == PeerPartyMode::Split).then(|| {
                let plan = split_screen_plan(pads as f64, game);
                BuildPeerPartyCommandSplit {
                    players: plan.players,
                    keyboard_mouse: plan.keyboard_mouse,
                }
            });
        if self.stray_peer_party().await == Some(true) {
            anyhow::bail!(t_main("mainPeerParty.busy", None));
        }
        let verdict = self.verdict_for_play(game, EligibilityPurpose::Lan).await?;
        let verdict_exe = verdict.exe.clone().filter(|exe| !exe.is_empty());
        let verdict_exe = match (verdict.blocked.is_some(), verdict_exe) {
            (false, Some(exe)) => exe,
            _ => anyhow::bail!(t_main(
                "mainPeerParty.notOffered",
                Some(&translate_vars! {
                    "title" => game.title.clone(),
                    "reason" => verdict.reason.clone().unwrap_or_else(|| "unknown".to_string()),
                }),
            )),
        };
        // The remembered launch option's program when it is one PeerParty can start (inside the scanned game
        // folder).
        let RememberedRun { run, option_id } = remembered_run(game);
        // PORT-NOTE: TS told "the game itself" by identity (`run === game`); remembered_run answers with the default
        // option's id in exactly those cases.
        let option_exe = if option_id == DEFAULT_OPTION_ID {
            None
        } else {
            self.resolve_exe(&run).await
        };
        let game_exe = option_exe.unwrap_or(verdict_exe);
        let tag = siblings::ensure_lan(self, set_progress.clone(), &game_id).await?;
        self.state.lock().installed_version = Some(tag.clone());
        // A PeerParty before 2.0 (kept when GitHub could not be reached) runs 4 copies at most.
        if let Some(plan) = &mut split {
            if LEGACY_TAG.is_match(&tag) && plan.players > LEGACY_MAX_PLAYERS {
                *plan = BuildPeerPartyCommandSplit {
                    players: LEGACY_MAX_PLAYERS,
                    keyboard_mouse: pads < LEGACY_MAX_PLAYERS,
                };
            }
        }
        if !self.busy().await {
            ensure_portable_prefs(&self.data_dir, &self.log).await?;
        } else {
            tokio::fs::create_dir_all(&self.data_dir).await?;
        }
        if let Some(blocked) = self.launch_blocked(game) {
            anyhow::bail!(blocked);
        }
        self.ensure_steam(game).await;
        set_progress(progress_of(
            Some(&game_id),
            PeerPartyProgressPhase::Starting,
            Some(t_main(
                if split.is_some() {
                    "mainPeerParty.startingSplit"
                } else {
                    "mainPeerParty.starting"
                },
                None,
            )),
        ));
        tokio::fs::create_dir_all(&self.logs_dir).await?;
        let cmd = build_peer_party_command(BuildPeerPartyCommandOptions {
            peer_party_exe: path_text(&self.exe_path),
            logs_dir: path_text(&self.logs_dir),
            game_exe: game_exe.clone(),
            game: &run,
            env: process_env(),
            handoff_dir: &safe_handoff_dir,
            split,
            offline: None,
        });
        let title = game.title.clone();
        let described_exe = game_exe.clone();
        let describe = move |pid: &str| {
            let split_text = match split {
                Some(plan) => format!(
                    " in split-screen, {} players{}",
                    plan.players,
                    if plan.keyboard_mouse {
                        " (player 1 on keyboard and mouse)"
                    } else {
                        ""
                    }
                ),
                None => String::new(),
            };
            format!("PeerParty {tag}: started {title} ({described_exe}){split_text}, pid {pid}")
        };
        let result = self.spawn_tracked(SpawnTracked {
            game,
            game_exe,
            cmd,
            mode: mode.into(),
            option_id,
            logs_dir: &self.logs_dir,
            reason: if split.is_some() {
                "PeerParty split-screen"
            } else {
                "PeerParty"
            },
            describe: &describe,
            players: split.map(|plan| plan.players),
        })?;
        set_progress(progress_of(
            Some(&game_id),
            PeerPartyProgressPhase::Done,
            None,
        ));
        Ok(result)
    }

    /// Spawns PeerParty detached (its error line goes to a launch log), has the launcher track it as the game, and
    /// keeps it as the session until it exits. Errors when it could not be spawned.
    fn spawn_tracked(self: &Arc<Self>, input: SpawnTracked<'_>) -> anyhow::Result<LaunchResult> {
        let game = input.game;
        let game_exe = input.game_exe;
        let cmd = input.cmd;
        let mode = input.mode;
        let option_id = input.option_id;
        let launch_log = input.logs_dir.join(format!("launch-{}.txt", now_ms()));
        // A file, not a pipe, takes PeerParty's error line: a pipe broken when PlayOut quits could end it. The file
        // is closed here once the spawn has it (or failed).
        let stderr = std::fs::File::create(&launch_log)?;
        let child = (self.spawn)(
            &cmd.file,
            &cmd.args,
            PeerPartySpawnOptions {
                cwd: cmd.cwd.clone(),
                env: cmd.env.clone(),
                detached: true,
                windows_hide: false,
                stderr: Some(stderr),
            },
        )?;
        let pid_text = child
            .pid()
            .map_or_else(|| "undefined".to_string(), |pid| pid.to_string());
        self.log.info((input.describe)(&pid_text));
        // PeerParty lives until its last copy exits, so tracking it alone covers every copy of a split-screen
        // session.
        self.deps.launcher.track(
            game,
            child.clone(),
            Some(TrackOptions {
                handoff_dir: game
                    .install_dir
                    .as_deref()
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from),
                reason: Some(input.reason.to_string()),
                launched: Some(LaunchedOption {
                    option_id: option_id.clone(),
                    exe: (option_id != DEFAULT_OPTION_ID).then(|| game_exe.clone()),
                }),
            }),
        );
        let started_at = iso_now();
        let session = PeerPartySession {
            game_id: game.id.clone(),
            title: game.title.clone(),
            started_at: started_at.clone(),
            exe: game_exe,
            pid: child.pid().map(i64::from),
            mode: Some(mode),
            players: input.players,
        };
        self.state.lock().current = Some(Current {
            session: session.clone(),
            game: game.clone(),
            child: child.clone(),
        });
        self.emit_session(Some(session));
        let spawned_at = now_ms();
        let inner = Arc::clone(self);
        let game = game.clone();
        tokio::spawn(crate::main_process::log_panic(
            self.log.clone(),
            async move {
                let exit = child.exited().await;
                inner.clear_current(&child);
                // After an Offline Mode session: a newer nightly build waited for it (at most one check a day).
                let refresh = mode == PeerPartySessionMode::Offline
                    && inner.offline_on()
                    && !inner.disposed();
                let ended = inner.on_exit(
                    &game,
                    &launch_log,
                    exit.code,
                    now_ms() - spawned_at,
                    mode,
                    &option_id,
                );
                let refreshed = async {
                    if refresh {
                        inner
                            .refresh_offline(RefreshOfflineOptions::default())
                            .await;
                    }
                };
                tokio::join!(ended, refreshed);
            },
        ));
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: Some(started_at),
        })
    }

    // --- Offline Mode ----------------------------------------------------------------------------------------

    fn offline_snapshot(&self) -> OfflineModeStatus {
        let st = self.state.lock();
        OfflineModeStatus {
            installed: st.offline_info.installed,
            name: st.offline_info.name.clone(),
            commit: st.offline_info.commit.clone(),
            checked_at: st.offline_info.checked_at.clone(),
            progress: st.offline_progress.clone(),
            error: st.offline_error.clone(),
        }
    }

    fn emit_offline(&self) {
        if !self.disposed() {
            self.events
                .emit(PlayOutEvent::PeerpartyOffline(self.offline_snapshot()));
        }
    }

    async fn reload_offline_info(&self) {
        let (record, installed) = tokio::join!(
            siblings::offline_record(&self.offline_root),
            siblings::offline_is_installed(&self.offline_root, &self.platform)
        );
        let info = OfflineInfo {
            installed,
            name: record
                .as_ref()
                .filter(|_| installed)
                .map(|record| record.name.clone()),
            commit: record
                .as_ref()
                .filter(|_| installed)
                .and_then(|record| record.commit.clone()),
            checked_at: record
                .map(|record| record.checked_at)
                .filter(|at| !at.is_empty()),
        };
        self.state.lock().offline_info = info;
    }

    /// Every step of an Offline Mode download: Settings' status line, and the game of a Play waiting for it.
    fn on_offline_progress(&self, p: PeerPartyProgress) {
        let waiter = {
            let mut st = self.state.lock();
            st.offline_progress = if ended(&p) {
                None
            } else {
                Some(PeerPartyProgress {
                    game_id: None,
                    ..p.clone()
                })
            };
            st.offline_waiter.clone()
        };
        self.emit_offline();
        if let Some(waiter) = waiter {
            self.set_progress_all(PeerPartyProgress {
                game_id: Some(waiter),
                mode: Some(PeerPartySessionMode::Offline),
                ..p
            });
        }
    }

    fn offline_progress_fn(self: &Arc<Self>) -> ProgressFn {
        let inner = Arc::clone(self);
        Arc::new(move |p: PeerPartyProgress| inner.on_offline_progress(p))
    }

    async fn offline_status(&self) -> OfflineModeStatus {
        self.reload_offline_info().await;
        self.offline_snapshot()
    }

    async fn refresh_offline(
        self: &Arc<Self>,
        options: RefreshOfflineOptions,
    ) -> OfflineModeStatus {
        // A newer build never replaces the one running a game (ensure_offline_peer_party also checks, for any
        // PeerParty).
        let offline_runs = self
            .current()
            .is_some_and(|(session, _, _)| session.mode == Some(PeerPartySessionMode::Offline));
        if offline_runs {
            return self.offline_status().await;
        }
        self.state.lock().offline_error = None;
        let force = options.force.unwrap_or(false);
        if let Err(err) = siblings::ensure_offline(self, false, force, None).await {
            let text = error_text(&err);
            self.log.warn(format!("PeerParty Offline: {text}"));
            self.state.lock().offline_error = Some(text);
        }
        self.state.lock().offline_progress = None;
        self.reload_offline_info().await;
        self.emit_offline();
        self.offline_snapshot()
    }

    async fn play_offline(
        self: &Arc<Self>,
        game_id: &str,
        options: PlayOfflineOptions,
    ) -> OfflinePlayOutcome {
        let Some(game) = self.view(game_id).filter(|_| self.offline_on()) else {
            return normal(None);
        };
        if let Some((session, _, _)) = self.current() {
            if session.game_id == game_id {
                return refused(t_main(
                    "mainPeerParty.alreadyRunning",
                    Some(&translate_vars! { "title" => session.title }),
                ));
            }
            return normal(Some(starts_normally(
                &game,
                &t_main(
                    "mainPeerParty.offline.alreadyRunningOther",
                    Some(&translate_vars! { "title" => session.title }),
                ),
            )));
        }
        let while_starting = |starting: &Game| {
            if starting.id == game_id {
                return refused(t_main(
                    "mainPeerParty.alreadyStartingThis",
                    Some(&translate_vars! { "title" => game.title.clone() }),
                ));
            }
            // Another game being started through PeerParty: this one starts normally, as with one running (above).
            normal(Some(starts_normally(
                &game,
                &t_main(
                    "mainPeerParty.alreadyStarting",
                    Some(&translate_vars! { "title" => starting.title.clone() }),
                ),
            )))
        };
        let starting = self.state.lock().starting.clone();
        if let Some(starting) = starting {
            return while_starting(&starting);
        }
        // Running already (started normally): the launcher answers as it always does.
        if self
            .deps
            .launcher
            .running()
            .is_some_and(|running| running.game_id == game_id)
        {
            return normal(None);
        }
        // A launch option gone is the launcher's to report; a tool starts as a tool.
        let ask = ChosenOptionOptions {
            launch_option_id: options.launch_option_id,
        };
        let Some(chosen) = chosen_option(&game, &ask).ok().filter(|c| c.is_play) else {
            return normal(None);
        };
        // PeerParty starts the game's program, so Steam's launch-option menu never applies (as remembered_run).
        let run = game_with_option(&game, &chosen, LaunchContext { streamed: true });
        // PORT-NOTE: TS ran from the `starting` check to here without a pause; on several threads another start can
        // come between, and is answered as the check above would have.
        let taken = {
            let mut st = self.state.lock();
            match &st.starting {
                Some(starting) => Some(starting.clone()),
                None => {
                    st.starting = Some(game.clone());
                    None
                }
            }
        };
        if let Some(starting) = taken {
            return while_starting(&starting);
        }
        let _starting = StartingGuard(Arc::clone(self));
        self.start_offline(&game, &run, &chosen.id).await
    }

    fn set_offline_progress(
        &self,
        game_id: &str,
        phase: PeerPartyProgressPhase,
        message: Option<String>,
    ) {
        self.set_progress_all(PeerPartyProgress {
            mode: Some(PeerPartySessionMode::Offline),
            ..progress_of(Some(game_id), phase, message)
        });
    }

    /// The end of an Offline Mode start: the game page is not left "busy".
    fn finish_offline(&self, game_id: &str, outcome: OfflinePlayOutcome) -> OfflinePlayOutcome {
        match &outcome {
            OfflinePlayOutcome::Failed { result } => self.set_offline_progress(
                game_id,
                PeerPartyProgressPhase::Failed,
                Some(
                    result
                        .error
                        .as_ref()
                        .map(|error| error.message.clone())
                        .unwrap_or_default(),
                ),
            ),
            _ => self.set_offline_progress(game_id, PeerPartyProgressPhase::Done, None),
        }
        outcome
    }

    async fn start_offline(
        self: &Arc<Self>,
        game: &Game,
        run: &Game,
        option_id: &str,
    ) -> OfflinePlayOutcome {
        self.set_offline_progress(
            &game.id,
            PeerPartyProgressPhase::Checking,
            Some(t_main("mainPeerParty.checking", None)),
        );
        match self.start_offline_now(game, run, option_id).await {
            Ok(outcome) => outcome,
            Err(err) => {
                let text = error_text(&err);
                self.log
                    .warn(format!("PeerParty Offline: {}: {text}", game.title));
                self.finish_offline(&game.id, normal(Some(starts_normally(game, &text))))
            }
        }
    }

    /// The body of [`Inner::start_offline`]'s `try`.
    async fn start_offline_now(
        self: &Arc<Self>,
        game: &Game,
        run: &Game,
        option_id: &str,
    ) -> anyhow::Result<OfflinePlayOutcome> {
        let game_id = game.id.as_str();
        let finish = |outcome: OfflinePlayOutcome| self.finish_offline(game_id, outcome);
        let verdict = self
            .verdict_for_play(game, EligibilityPurpose::Offline)
            .await?;
        if verdict.blocked.is_some() {
            if offline_falls_through(verdict.blocked) {
                return Ok(finish(normal(None)));
            }
            self.log.info(format!(
                "PeerParty Offline: {} starts normally: {}",
                game.title,
                verdict.reason.as_deref().unwrap_or("null")
            ));
            return Ok(finish(normal(Some(starts_normally(
                game,
                verdict.reason.as_deref().unwrap_or(""),
            )))));
        }
        // The chosen launch option's own program; one PeerParty cannot start is no reason to start another program.
        let game_exe = self
            .offline_program(run, option_id, verdict.exe.clone())
            .await
            .filter(|exe| !exe.is_empty());
        let Some(game_exe) = game_exe else {
            self.log.info(format!(
                "PeerParty Offline: {} starts normally: no program found",
                game.title
            ));
            return Ok(finish(normal(Some(starts_normally(
                game,
                &t_main("mainPeerParty.blocked.noExe", None),
            )))));
        };
        if self.stray_peer_party().await == Some(true) {
            return Ok(finish(normal(Some(starts_normally(
                game,
                &t_main("mainPeerParty.offline.busy", None),
            )))));
        }
        self.state.lock().offline_waiter = Some(game_id.to_string());
        let ensured = siblings::ensure_offline(self, true, false, Some(game_id)).await;
        let stopped = match &ensured {
            Ok(_) => {
                self.state.lock().offline_error = None;
                None
            }
            Err(err) => {
                let text = error_text(err);
                self.state.lock().offline_error = Some(text.clone());
                self.log.warn(format!(
                    "PeerParty Offline: {} starts normally: {text}",
                    game.title
                ));
                // The error says what failed ("PeerParty for Offline Mode could not be downloaded: …").
                Some(finish(normal(Some(starts_normally(game, &text)))))
            }
        };
        // TS `finally`: whether or not the download worked.
        {
            let mut st = self.state.lock();
            st.offline_waiter = None;
            st.offline_progress = None;
        }
        self.reload_offline_info().await;
        self.emit_offline();
        if let Some(outcome) = stopped {
            return Ok(outcome);
        }
        let exe = ensured?;
        if !self.busy().await {
            ensure_portable_prefs(&self.offline_data_dir, &self.log).await?;
        } else {
            tokio::fs::create_dir_all(&self.offline_data_dir).await?;
        }
        if let Some(blocked) = self.launch_blocked(game) {
            return Ok(finish(refused(blocked)));
        }
        if let Some(before_game_launch) = &self.deps.before_game_launch {
            let before = before_game_launch(run, BeforeGameLaunchOptions { streamed: false }).await;
            if let Some(error) = before {
                return Ok(finish(OfflinePlayOutcome::Failed {
                    result: LaunchResult {
                        ok: false,
                        error: Some(error),
                        started_at: None,
                    },
                }));
            }
        }
        self.ensure_steam(game).await;
        self.set_offline_progress(
            game_id,
            PeerPartyProgressPhase::Starting,
            Some(t_main("mainPeerParty.offline.starting", None)),
        );
        tokio::fs::create_dir_all(&self.offline_logs_dir).await?;
        let cmd = build_peer_party_command(BuildPeerPartyCommandOptions {
            peer_party_exe: exe,
            logs_dir: path_text(&self.offline_logs_dir),
            game_exe: game_exe.clone(),
            game: run,
            env: process_env(),
            handoff_dir: &safe_handoff_dir,
            split: None,
            offline: Some(true),
        });
        let build = self
            .state
            .lock()
            .offline_info
            .name
            .clone()
            .unwrap_or_else(|| "nightly".to_string());
        let title = game.title.clone();
        let described_exe = game_exe.clone();
        let describe = move |pid: &str| {
            format!("PeerParty Offline ({build}): started {title} ({described_exe}), pid {pid}")
        };
        let spawned = self.spawn_tracked(SpawnTracked {
            game,
            game_exe,
            cmd,
            mode: PeerPartySessionMode::Offline,
            option_id: option_id.to_string(),
            logs_dir: &self.offline_logs_dir,
            reason: "PeerParty Offline Mode",
            describe: &describe,
            players: None,
        });
        match spawned {
            Ok(result) => Ok(finish(OfflinePlayOutcome::Started { result })),
            Err(err) => {
                let why =
                    blocked_by_system(&self.platform, &err).unwrap_or_else(|| error_text(&err));
                self.log.warn(format!(
                    "PeerParty Offline: {} could not be started through it: {why}",
                    game.title
                ));
                Ok(finish(normal(Some(starts_normally(game, &why)))))
            }
        }
    }

    async fn on_exit(
        &self,
        game: &Game,
        launch_log: &Path,
        code: Option<i32>,
        ran_ms: i64,
        mode: PeerPartySessionMode,
        option_id: &str,
    ) {
        let code_text = code.map_or_else(
            || "null".to_string(),
            |code| crate::launcher::types::node_exit_code(code).to_string(),
        );
        if code == Some(0) || code.is_none() || ran_ms > EARLY_EXIT_MS {
            self.log.info(format!(
                "PeerParty: {} ended (exit code {code_text})",
                game.title
            ));
            return;
        }
        let text = tokio::fs::read(launch_log)
            .await
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        let Some(said) = peer_party_failure(&text) else {
            self.log.info(format!(
                "PeerParty: {} ended early (exit code {code_text})",
                game.title
            ));
            return;
        };
        // Offline Mode: PeerParty refused the game (its own anti-cheat check) or could not start it, so it starts
        // normally.
        if mode == PeerPartySessionMode::Offline && !self.disposed() {
            self.log.warn(format!(
                "PeerParty Offline: {} starts normally: PeerParty said {said}",
                game.title
            ));
            // PORT-NOTE: the launcher's `launch` answers with its error instead of failing, so the TS `catch` (a
            // 'launch:error' made from the thrown error) has no counterpart.
            let result = self
                .deps
                .launcher
                .launch(
                    game,
                    Some(LaunchOptions {
                        launch_option_id: Some(option_id.to_string()),
                        ..LaunchOptions::default()
                    }),
                )
                .await;
            if self.disposed() {
                return;
            }
            if result.ok {
                self.events.emit(PlayOutEvent::PeerpartyOfflineNotice(
                    PeerpartyOfflineNoticePayload {
                        game_id: game.id.clone(),
                        title: game.title.clone(),
                        message: starts_normally(game, &said),
                    },
                ));
            } else if let Some(error) = result.error {
                self.events
                    .emit(PlayOutEvent::LaunchError(LaunchErrorPayload {
                        game_id: game.id.clone(),
                        error,
                        launch_option_id: Some(option_id.to_string()),
                    }));
            }
            return;
        }
        let message = t_main(
            "mainPeerParty.couldNotStart",
            Some(&translate_vars! { "title" => game.title.clone(), "error" => said }),
        );
        self.log.warn(&message);
        if !self.disposed() {
            self.events
                .emit(PlayOutEvent::LaunchError(LaunchErrorPayload {
                    game_id: game.id.clone(),
                    error: LaunchError {
                        kind: LaunchErrorKind::Failed,
                        message,
                        emulator_id: None,
                        core_file: None,
                    },
                    launch_option_id: None,
                }));
        }
    }

    /// The processes of `before` still running now: the same pid and, where known, the same start time (a pid can
    /// be given to a new process once the old one is gone).
    async fn still_running(&self, before: &[ProcessInfo]) -> Vec<ProcessInfo> {
        if before.is_empty() {
            return Vec::new();
        }
        let now = self.processes().await.unwrap_or_default();
        before
            .iter()
            .filter(|p| {
                now.iter().any(|q| {
                    q.pid == p.pid && (p.created_at.is_none() || q.created_at == p.created_at)
                })
            })
            .cloned()
            .collect()
    }

    /// Split-screen's Close game. Windows: PeerParty's window closes first (each copy saves), then the launcher ends
    /// what is left. Linux: PeerParty treats SIGTERM as a crash and dies at once, leaving its copies (each in a
    /// process group of its own) running, so it is not signalled; its copies get SIGTERM instead (a Linux game can
    /// save on it, a Wine/Proton copy closes) and PeerParty ends by itself once the last one is gone. Whatever of the
    /// session is still there after SPLIT_CLOSE_MS (the copies, then PeerParty) gets SIGKILL before the launcher's
    /// stop.
    async fn stop(&self, game_id: &str) -> Option<bool> {
        let (session, game, child) = self.current()?;
        if session.game_id != game_id || session.mode != Some(PeerPartySessionMode::Split) {
            return None;
        }
        let linux = self.platform != "win32";
        let mut copies: Vec<ProcessInfo> = Vec::new();
        if let Some(pid) = child.pid() {
            self.log.info(format!(
                "PeerParty: closing the split-screen session of {}",
                game.title
            ));
            if linux {
                // Read before anything ends: a copy whose PeerParty is gone has a new parent and is no longer found.
                copies = descendants_of(&self.processes().await.unwrap_or_default(), pid);
                self.log.info(format!(
                    "PeerParty: asking {} process(es) of the session to close",
                    copies.len()
                ));
                for p in &copies {
                    (self.signal)(p.pid, "SIGTERM");
                }
            } else if let Err(err) = (self.close_gently)(pid).await {
                self.log
                    .warn(format!("PeerParty: close request: {}", error_text(&err)));
            }
        }
        // An exit that already happened wins over a sleep that is over at once (as the order of TS's Promise.race).
        let closed = tokio::select! {
            biased;
            _ = child.exited() => true,
            _ = self.sleep(SPLIT_CLOSE_MS) => false,
        };
        let mut left = if linux {
            self.still_running(&copies).await
        } else {
            Vec::new()
        };
        // PeerParty gone before its copies: they still get the same time to close before they are ended.
        if closed && !left.is_empty() {
            self.sleep(SPLIT_CLOSE_MS).await;
            left = self.still_running(&left).await;
        }
        if !left.is_empty() {
            self.log.warn(format!(
                "PeerParty: ending {} process(es) of the session that did not close",
                left.len()
            ));
            for p in &left {
                (self.signal)(p.pid, "SIGKILL");
            }
        }
        if closed {
            return Some(true);
        }
        self.log
            .warn("PeerParty: the split-screen session did not close in time; ending it");
        if linux {
            if let Some(pid) = child.pid() {
                (self.signal)(pid, "SIGKILL");
            }
        }
        Some(self.deps.launcher.stop(game_id).await)
    }

    fn dispose(&self) {
        self.disposed.store(true, Ordering::SeqCst);
        let (timer, text) = {
            let mut st = self.state.lock();
            (st.save_timer.take(), Self::cache_text(&st.cache))
        };
        if let Some(timer) = timer {
            timer.abort();
            let saved = std::fs::create_dir_all(&self.root)
                .and_then(|()| std::fs::write(&self.cache_file, text));
            if let Err(err) = saved {
                self.log
                    .warn(format!("PeerParty: scan cache not saved: {err}"));
            }
        }
    }
}

/// The calls into the modules beside this one (release, offline_release, exe, scan, anticheat), each in one place.
mod siblings {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use playout_shared::peerparty::PeerPartyService as PeerPartyServiceId;
    use playout_shared::types::Game;

    use super::super::exe::{node_exe_io, resolve_peer_party_exe, ExeIo};
    use super::super::offline_release::{
        ensure_offline_peer_party, offline_installed, offline_programs, read_offline_record,
        OfflineEnsureOptions, OfflineEnsureReason, OfflineInstallRecord, OfflineReleaseDeps,
    };
    use super::super::release::{
        ensure_peer_party, peer_party_asset, read_install_record, EnsurePeerPartyOptions,
        ReleaseDeps,
    };
    use super::super::scan::{scan_network_services, NetworkScanTarget};
    use super::{path_text, Inner, ProgressFn};
    use crate::logger::Logger;
    use crate::upgrades::anticheat::{scan_anti_cheat, AntiCheatScanError, FsIo, NodeFsIo};

    /// The file of PeerParty's release for a system (`peerPartyAsset(platform).name`).
    pub(super) fn asset_name(platform: &str) -> String {
        peer_party_asset(Some(platform)).name
    }

    /// `offlinePrograms(platform)`.
    pub(super) fn offline_program_names(platform: &str) -> Vec<String> {
        offline_programs(Some(platform))
    }

    /// `nodeFsIo`.
    pub(super) fn default_fs_io() -> Arc<dyn FsIo> {
        Arc::new(NodeFsIo)
    }

    /// `nodeExeIo`.
    pub(super) fn default_exe_io() -> Arc<dyn ExeIo> {
        node_exe_io()
    }

    /// `(await readInstallRecord(root))?.tag ?? null`.
    pub(super) async fn installed_tag(root: &Path) -> Option<String> {
        read_install_record(root).await.map(|record| record.tag)
    }

    /// `resolvePeerPartyExe(game, exeIo)`.
    ///
    /// PORT-NOTE: TS wrapped every call in `.catch(() => null)`; the port answers None itself.
    pub(super) async fn resolve_exe(game: &Game, io: &Arc<dyn ExeIo>) -> Option<String> {
        resolve_peer_party_exe(game, Some(&**io)).await
    }

    /// `scanAntiCheat(installDir, fsIo)`: (names, complete).
    pub(super) async fn anti_cheat_scan(
        install_dir: &str,
        io: &Arc<dyn FsIo>,
    ) -> anyhow::Result<(Vec<String>, bool)> {
        let scan = scan_anti_cheat(install_dir.as_ref(), Some(&**io))
            .await
            .map_err(anyhow::Error::from)?;
        Ok((scan.names, scan.complete))
    }

    /// `err instanceof AntiCheatScanError`.
    pub(super) fn is_anti_cheat_scan_error(err: &anyhow::Error) -> bool {
        err.chain()
            .any(|cause| cause.downcast_ref::<AntiCheatScanError>().is_some())
    }

    /// `scanNetworkServices({ installDir, exe, source: game.source }, fsIo, log)`: (services, complete).
    pub(super) async fn network_services(
        install_dir: &str,
        exe: Option<&str>,
        game: &Game,
        io: &Arc<dyn FsIo>,
        log: &Logger,
    ) -> (Vec<PeerPartyServiceId>, bool) {
        let target = NetworkScanTarget {
            install_dir: PathBuf::from(install_dir),
            exe: exe.map(PathBuf::from),
            source: game.source.as_str().to_string(),
        };
        let scan = scan_network_services(&target, Some(&**io), Some(log), None).await;
        (scan.services, scan.complete)
    }

    /// `ensurePeerParty({ dir: root, platform, log, busy, onProgress, fetch }, { gameId })`: the release's tag.
    pub(super) async fn ensure_lan(
        inner: &Arc<Inner>,
        on_progress: ProgressFn,
        game_id: &str,
    ) -> anyhow::Result<String> {
        let deps = ReleaseDeps {
            dir: inner.root.clone(),
            platform: Some(inner.platform.clone()),
            log: inner.log.clone(),
            busy: inner.busy_fn(),
            on_progress: Some(on_progress),
            fetch: inner.deps.fetch.clone(),
            now: None,
        };
        let ensured = ensure_peer_party(
            &deps,
            EnsurePeerPartyOptions {
                force: false,
                game_id: Some(game_id.to_string()),
            },
        )
        .await?;
        Ok(ensured.tag)
    }

    /// `ensureOfflinePeerParty(offlineDeps, { reason, force?, gameId? })`: the program to start. `play`: a game is
    /// being started (reason 'play'), else a background check ('refresh').
    pub(super) async fn ensure_offline(
        inner: &Arc<Inner>,
        play: bool,
        force: bool,
        game_id: Option<&str>,
    ) -> anyhow::Result<String> {
        let deps = OfflineReleaseDeps {
            dir: inner.offline_root.clone(),
            platform: Some(inner.platform.clone()),
            log: inner.log.clone(),
            busy: inner.busy_fn(),
            on_progress: Some(inner.offline_progress_fn()),
            fetch: inner.deps.fetch.clone(),
            now: None,
            rename: None,
        };
        let ensured = ensure_offline_peer_party(
            &deps,
            OfflineEnsureOptions {
                reason: if play {
                    OfflineEnsureReason::Play
                } else {
                    OfflineEnsureReason::Refresh
                },
                force: force.then_some(true),
                game_id: game_id.map(str::to_string),
            },
        )
        .await?;
        Ok(path_text(&ensured.exe))
    }

    /// `readOfflineRecord(offlineRoot)`.
    pub(super) async fn offline_record(offline_root: &Path) -> Option<OfflineInstallRecord> {
        read_offline_record(offline_root).await
    }

    /// `offlineInstalled(offlineRoot, platform)`.
    pub(super) async fn offline_is_installed(offline_root: &Path, platform: &str) -> bool {
        offline_installed(offline_root, Some(platform)).await
    }
}
