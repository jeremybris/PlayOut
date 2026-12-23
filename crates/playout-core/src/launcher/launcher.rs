//! Starting a game: the launch plan (what to spawn or which store link to open), the launch itself, and closing the
//! running game again (port of `src/main/launcher/launcher.ts`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::launch_options::{
    chosen_option, game_with_option, option_exe, resolve_launch_options, ChosenOptionOptions,
    LaunchContext, ResolvedLaunchOption, DEFAULT_OPTION_ID,
};
use playout_shared::panics::panic_text;
use playout_shared::translate_vars;
use playout_shared::types::{
    Game, LaunchError, LaunchErrorKind, LaunchResult, LaunchSpec, PlayOutEvent, PlayOutEventName,
    SourceId, TrackingSpec,
};
use regex::Regex;
use serde_json::Value;

use super::process_monitor::{find_by_names, normalize_process_name, ProcessInfo};
use super::session_tracker::{EndOptions, SessionTracker, TrackedLaunch, TrackedSession};
use super::types::{
    BeforeGameLaunchOptions, ChildProcess, GameProcess, LaunchBlockedFn, LaunchOptions,
    LaunchedOption, LauncherService, RunningGame, TrackOptions,
};
use crate::emulation::find_rules::{process_env, search_path};
use crate::emulation::types::EmulationService;
use crate::events::EventBus;
use crate::host::host;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::services::library_service::ActiveSession;
use crate::system::powershell::{ps_quote, run_power_shell, PowerShellOptions, PowerShellResult};
use crate::util::fs::{error_code, is_directory, is_file, path_exists};
use crate::util::paths::{is_inside, known_folders, normalize_path};

pub use playout_shared::launch_options::tokenize_args;

/// What a Windows shortcut points at (Electron's shell.readShortcutLink).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutTarget {
    pub target: String,
    /// Raw command line of the shortcut, as typed in its properties dialog.
    pub args: Option<String>,
    pub cwd: Option<String>,
}

/// Node's `stdio` option, the two values the launcher uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpawnStdio {
    /// The child shares PlayOut's streams (Node's default is `pipe`; nothing here asks for it).
    #[default]
    Inherit,
    /// `'ignore'`: the child's three streams go nowhere.
    Ignore,
}

/// Node's `SpawnOptions`, the parts the launcher sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnOptions {
    pub cwd: Option<String>,
    /// The child outlives PlayOut and leads its own process group.
    pub detached: bool,
    pub stdio: SpawnStdio,
    /// Start without showing a window (%HIDEWINDOW% emulator commands).
    pub windows_hide: bool,
    /// The arguments are already one quoted command line (the cmd.exe wrapper): pass them through untouched.
    pub windows_verbatim_arguments: bool,
}

/// A process that could not be started: the error of Node's ChildProcess `'error'` event (`err.code`,
/// `err.message`), which is also what a `spawn()` that throws gave.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SpawnError {
    /// libuv's name of the failure (`ENOENT`, `EACCES`); empty when it has none.
    pub code: String,
    pub message: String,
}

impl SpawnError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        SpawnError {
            code: code.to_string(),
            message: message.into(),
        }
    }

    /// Node's wording for a failed spawn: `spawn <file> ENOENT`. An error it has no name for (a program on a share that
    /// cannot be reached: `UNKNOWN`) says what the system said.
    pub fn from_io(file: &str, err: &std::io::Error) -> Self {
        let code = error_code(err);
        let message = if matches!(code, "" | "UNKNOWN") {
            format!("spawn {file}: {err}")
        } else {
            format!("spawn {file} {code}")
        };
        SpawnError::new(code, message)
    }
}

/// The options of [`LaunchIo::run_power_shell`] (TS: the inline `{ timeoutMs }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunPowerShellOptions {
    pub timeout_ms: u64,
}

/// The side effects of a launch, injectable for tests.
///
/// PORT-NOTE: TS took a `Partial<LaunchIo>` and filled the rest in from its default object. Here every method has
/// the default behaviour as its body, so a test overrides only what it fakes and [`DefaultLaunchIo`] overrides
/// nothing. `spawn` answers at once with the child or the error (Node reported both later, through the child's
/// `'spawn'` / `'error'` events), and `now` is added: the tests moved the clock by replacing `Date.now`.
#[async_trait]
pub trait LaunchIo: Send + Sync {
    async fn open_external(&self, uri: &str) -> anyhow::Result<()> {
        default_open_external(uri).await
    }

    fn spawn(
        &self,
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> Result<ChildProcess, SpawnError> {
        spawn_process(file, args, options)
    }

    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }

    /// One-shot PowerShell for the elevated (UAC) start; never reached in tests with a fake.
    async fn run_power_shell(
        &self,
        script: &str,
        options: RunPowerShellOptions,
    ) -> anyhow::Result<PowerShellResult> {
        run_power_shell(
            script,
            Some(PowerShellOptions {
                timeout_ms: Some(options.timeout_ms as _),
            }),
        )
        .await
        .outcome()
    }

    /// Resolve a .lnk; fails when the file is not a readable shortcut.
    async fn read_shortcut_link(&self, file: &str) -> anyhow::Result<ShortcutTarget> {
        default_read_shortcut_link(file).await
    }

    /// `taskkill /T /F /PID <pid>`; resolves when it finished, fails with its message when it failed.
    async fn kill_tree(&self, pid: u32) -> anyhow::Result<()> {
        default_kill_tree(pid).await
    }

    /// `Date.now()`.
    fn now(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// The real side effects: every method of [`LaunchIo`] as it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultLaunchIo;

impl LaunchIo for DefaultLaunchIo {}

/// The UAC consent dialog dismisses itself after about two minutes; the elevated start must outlive it so a slow
/// answer is never reported as a failure.
pub const ELEVATED_START_TIMEOUT_MS: u64 = 150_000;

/// What the launcher knows when an emulator game is about to start.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BeforeLaunchContext {
    /// How long ago (ms) a game PlayOut started with the same emulator ended; absent when none did since start-up.
    pub ended_ms_ago: Option<i64>,
    /// The process PlayOut spawned for that game (with ended_ms_ago, when known): whether it is still closing.
    pub pid: Option<u32>,
}

/// `GameLauncherDeps::before_launch`: `(emulator_id, exe, rom, context)`.
///
/// PORT-NOTE: `LauncherDeps::before_launch` (types.rs) cannot fail; this one can, as the TS one could throw, and
/// `create_launcher` wraps the former into the latter.
pub type GameBeforeLaunchFn = Arc<
    dyn for<'a> Fn(
            &'a str,
            &'a Path,
            Option<&'a str>,
            Option<BeforeLaunchContext>,
        ) -> BoxFuture<'static, anyhow::Result<()>>
        + Send
        + Sync,
>;

/// `GameLauncherDeps::before_game_launch`: `(game, context)`; an error it answers refuses the start, a failure is
/// logged and the game starts.
pub type GameBeforeGameLaunchFn = Arc<
    dyn for<'a> Fn(
            &'a Game,
            BeforeGameLaunchOptions,
        ) -> BoxFuture<'static, anyhow::Result<Option<LaunchError>>>
        + Send
        + Sync,
>;

/// What `system::powershell::run_power_shell` answered, whether or not it reports a failure of its own.
trait PowerShellOutcome {
    fn outcome(self) -> anyhow::Result<PowerShellResult>;
}

impl PowerShellOutcome for PowerShellResult {
    fn outcome(self) -> anyhow::Result<PowerShellResult> {
        Ok(self)
    }
}

impl<E: Into<anyhow::Error>> PowerShellOutcome for Result<PowerShellResult, E> {
    fn outcome(self) -> anyhow::Result<PowerShellResult> {
        self.map_err(Into::into)
    }
}

/// The session tracker as the launcher uses it.
///
/// PORT-NOTE: in TS `SessionTracker` is an interface, which the launcher's tests stand in for with a fake. The
/// tracker is a struct here (session_tracker.rs), so the launcher takes this seam, which that struct implements.
#[async_trait]
pub trait LaunchTracker: Send + Sync {
    /// Begin a session for a game that was just started and watch it according to game.tracking.
    fn start(&self, launch: TrackedLaunch) -> ActiveSession;
    fn current(&self) -> Option<TrackedSession>;
    /// End the active session, if any. `restore: Some(false)` leaves a window we minimized alone.
    fn end(&self, options: Option<EndOptions>);
    /// Bring PlayOut back if a session minimized it (used when a replacement launch fails).
    fn restore_window(&self);
    /// The live processes the active session counts as the game, from a fresh process list.
    async fn game_processes(&self) -> anyhow::Result<Vec<ProcessInfo>>;
    /// End any session without touching the window and stop all timers (app quit).
    fn dispose(&self);
}

#[async_trait]
impl LaunchTracker for SessionTracker {
    fn start(&self, launch: TrackedLaunch) -> ActiveSession {
        SessionTracker::start(self, launch)
    }

    fn current(&self) -> Option<TrackedSession> {
        SessionTracker::current(self)
    }

    fn end(&self, options: Option<EndOptions>) {
        SessionTracker::end(self, options)
    }

    fn restore_window(&self) {
        SessionTracker::restore_window(self)
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        SessionTracker::game_processes(self).await
    }

    fn dispose(&self) {
        SessionTracker::dispose(self)
    }
}

/// The process list for name matching (TS `Pick<ProcessMonitor, 'listNames'>`).
pub type ListNamesFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Vec<ProcessInfo>>> + Send + Sync>;

#[derive(Clone)]
pub struct GameLauncherDeps {
    pub emulation: Arc<dyn EmulationService>,
    pub tracker: Arc<dyn LaunchTracker>,
    pub log: Logger,
    /// Process list for client pre-start checks (Battle.net); without it games launch directly.
    pub monitor: Option<ListNamesFn>,
    /// Called before an emulator game is spawned, with the emulator's find-rules id and executable (PlayOut's
    /// emulator setup refreshes Ryujinx's controllers). Its errors are logged and never stop the launch.
    pub before_launch: Option<GameBeforeLaunchFn>,
    /// Session ends ('session:ended'): how long ago the same emulator's last game ended reaches before_launch.
    pub events: Option<EventBus>,
    /// Why the game must not start now (an upgrade is rewriting its files), else None. Checked first by every
    /// launch, so Play, the play menu and a streamed start are all refused with this line.
    pub launch_blocked: Option<LaunchBlockedFn>,
    /// Called once a launch is planned, before anything starts (PC Saves copies a newer copy of a game's saves
    /// back): an error refuses the start with it; a failure is logged and the game starts. `streamed`: a paired
    /// PC's stream.
    pub before_game_launch: Option<GameBeforeGameLaunchFn>,
    pub io: Option<Arc<dyn LaunchIo>>,
}

/// Playnite's BattleNetGameController: the client is "up" once this many Battle.net processes exist.
pub const BATTLENET_READY_PROCESSES: usize = 5;
pub const BATTLENET_START_TIMEOUT_MS: i64 = 90_000;
const BATTLENET_SETTLE_MS: u64 = 5_000;
const BATTLENET_POLL_MS: u64 = 1_000;

/// How long stop() waits for a closed game's processes to disappear before it gives up on them.
pub const STOP_TIMEOUT_MS: i64 = 10_000;
const STOP_POLL_MS: u64 = 500;
/// taskkill's exit code when the process is already gone.
const TASKKILL_NOT_FOUND: i32 = 128;

/// Processes stop() never closes even when a session matches them: a bad install dir (a drive root, a profile
/// folder) or a hand-off into the shell must not take Windows or PlayOut down with the game.
const PROTECTED_PROCESS_NAMES: [&str; 21] = [
    "explorer",
    "svchost",
    "csrss",
    "wininit",
    "winlogon",
    "lsass",
    "services",
    "smss",
    "dwm",
    "sihost",
    "ctfmon",
    "fontdrvhost",
    "taskhostw",
    "runtimebroker",
    "startmenuexperiencehost",
    "shellexperiencehost",
    "searchhost",
    "textinputhost",
    "applicationframehost",
    "sunshine",
    "playout",
];

/// The `spawn` arm of a [`LaunchPlan`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnPlan {
    pub file: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub hide_window: bool,
    pub run_in_background: bool,
    /// Where the real game lives when the spawned process is only a launcher (see SessionTracker).
    pub handoff_dir: Option<String>,
    /// The find-rules id of the emulator this spawn starts (emulator games only).
    pub emulator_id: Option<String>,
    /// The game's file or folder (emulator games only).
    pub rom: Option<String>,
}

/// A validated launch, ready to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    Uri { uri: String },
    Spawn(SpawnPlan),
}

/// PORT-NOTE: the TS union `LaunchPlan | { error: LaunchError }` is a `Result` here.
pub type LaunchPlanResult = Result<LaunchPlan, LaunchError>;

/// The only schemes a `uri` launch hands to `shell.openExternal`: the store clients' own protocols. The providers
/// emit steam: (`steam://rungameid/<appid>`), com.epicgames.launcher: (`…://apps/<id>?action=launch`), origin2: (EA),
/// battlenet: and uplay: (Ubisoft); the `launch` of an owned, not installed record (installs/install_uri.rs) adds
/// goggalaxy:, msxbox: and ms-windows-store:. No provider launches through http(s):, file: or any other scheme, so a
/// library record carrying one (a damaged or tampered library.json, a record synced from elsewhere) is refused
/// instead of being opened by whatever program Windows has registered for it.
pub const ALLOWED_LAUNCH_SCHEMES: [&str; 8] = [
    "steam:",
    "com.epicgames.launcher:",
    "origin2:",
    "battlenet:",
    "uplay:",
    "goggalaxy:",
    "msxbox:",
    "ms-windows-store:",
];

/// Linux only: Epic and GOG games start through Heroic Games Launcher (providers/heroic.rs).
pub const LINUX_LAUNCH_SCHEMES: [&str; 1] = ["heroic:"];

static URI_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9.+-]*:)").expect("static regex"));

/// The scheme of a URI with its colon, lower-case ('steam:'); None when the text has none.
fn uri_scheme(uri: &str) -> Option<String> {
    URI_SCHEME
        .captures(uri)
        .map(|found| found[1].to_ascii_lowercase())
}

pub fn is_allowed_launch_uri(uri: &str) -> bool {
    let Some(scheme) = uri_scheme(uri) else {
        return false;
    };
    if ALLOWED_LAUNCH_SCHEMES.contains(&scheme.as_str()) {
        return true;
    }
    cfg!(target_os = "linux") && LINUX_LAUNCH_SCHEMES.contains(&scheme.as_str())
}

// ---------------------------------------------------------------------------
// Small JavaScript and Node equivalents
// ---------------------------------------------------------------------------

/// A JavaScript-truthy string: `None` for an absent or empty one.
fn truthy(text: Option<&str>) -> Option<&str> {
    text.filter(|text| !text.is_empty())
}

/// JavaScript's `\s`.
fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// JavaScript's `text.trim()`.
fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// Whether `c` separates path parts here (Node's `path` follows the platform).
fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Node's `path.dirname`.
fn dirname(file: &str) -> String {
    match Path::new(file).parent() {
        Some(parent) if parent.as_os_str().is_empty() => ".".to_string(),
        Some(parent) => parent.to_string_lossy().into_owned(),
        // A root (or nothing at all) is its own folder.
        None if file.is_empty() => ".".to_string(),
        None => file.to_string(),
    }
}

/// Node's `path.extname` (separators at the end do not count).
fn extname(file: &str) -> &str {
    let file = file.trim_end_matches(is_separator);
    let base = file.rsplit(is_separator).next().unwrap_or(file);
    if base == ".." {
        return "";
    }
    match base.rfind('.') {
        Some(dot) if dot > 0 => &base[dot..],
        _ => "",
    }
}

/// Node's `join(folders.systemDrive, name)`: `C:` + `\Windows` (never the drive-relative `C:Windows`).
fn under_drive(drive: &str, name: &str) -> String {
    let drive = drive.trim_end_matches(['\\', '/']);
    format!("{drive}{}{name}", std::path::MAIN_SEPARATOR)
}

/// `env.NAME`, when it is set to something.
fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// `process.env.SystemRoot || process.env.windir || join(systemDrive, 'Windows')`.
fn system_root() -> String {
    env_value("SystemRoot")
        .or_else(|| env_value("windir"))
        .unwrap_or_else(|| under_drive(&known_folders().system_drive, "Windows"))
}

/// JavaScript's `Number.parseInt(text, 10)`; `None` for NaN.
fn parse_int(text: &str) -> Option<i64> {
    let text = text.trim_start_matches(is_js_space);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    // More digits than an i64 holds is no pid either way.
    let value: i64 = digits[..end].parse().unwrap_or(i64::MAX);
    Some(if negative { -value } else { value })
}

static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\r?\n").expect("static regex"));

/// `err.message || String(err)`.
fn error_text(err: &anyhow::Error) -> String {
    let message = err.to_string();
    if message.is_empty() {
        format!("{err:?}")
    } else {
        message
    }
}

/// Run `future` to its end even when whoever waits for it stops waiting: a promise ran on by itself, a future that
/// is dropped (a closed screen, a paired PC that hung up) would stop halfway. Whoever polls first moves it on, so
/// `future` must not panic: of a shared future's callers only the one that polls it then would hear of that.
fn keep_running<T: Clone + Send + Sync + 'static>(future: &Shared<BoxFuture<'static, T>>) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        // What it answered goes to whoever waits for it.
        crate::main_process::spawn_awaited_on(&runtime, future.clone().map(|_| ()));
    }
}

fn failed(message: String) -> LaunchError {
    LaunchError {
        kind: LaunchErrorKind::Failed,
        message,
        emulator_id: None,
        core_file: None,
    }
}

fn refused(error: LaunchError) -> LaunchResult {
    LaunchResult {
        ok: false,
        error: Some(error),
        started_at: None,
    }
}

// ---------------------------------------------------------------------------
// The default side effects
// ---------------------------------------------------------------------------

async fn default_open_external(uri: &str) -> anyhow::Result<()> {
    if cfg!(target_os = "linux") && open_with_linux_client(uri).await? {
        return Ok(());
    }
    host().open_external(uri).await
}

async fn default_read_shortcut_link(file: &str) -> anyhow::Result<ShortcutTarget> {
    // Taken here: another thread does not see a host a test put in place for this one.
    let host = host();
    let path = std::path::PathBuf::from(file);
    let link =
        crate::main_process::spawn_blocking(move || host.read_shortcut_link(&path)).await??;
    Ok(ShortcutTarget {
        target: link.target,
        args: link.args,
        cwd: link.cwd,
    })
}

async fn default_kill_tree(pid: u32) -> anyhow::Result<()> {
    if !cfg!(windows) {
        return kill_tree_posix(pid).await;
    }
    let args = ["/T", "/F", "/PID", &pid.to_string()].map(str::to_string);
    let mut command = tokio::process::Command::new("taskkill.exe");
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .map_err(|err| SpawnError::from_io("taskkill.exe", &err))?;
    let command_failed = || format!("Command failed: taskkill.exe {}", args.join(" "));
    let output = match tokio::time::timeout(
        std::time::Duration::from_millis(15_000),
        child.wait_with_output(),
    )
    .await
    {
        Ok(output) => output?,
        // Past the timeout the taskkill itself is ended (dropped with kill_on_drop) and counts as failed.
        Err(_) => return Err(anyhow::anyhow!(command_failed())),
    };
    if output.status.success() || output.status.code() == Some(TASKKILL_NOT_FOUND) {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = js_trim(&stderr);
    Err(anyhow::anyhow!(if stderr.is_empty() {
        command_failed()
    } else {
        stderr.to_string()
    }))
}

/// Linux: hand a store URI straight to its client (`steam steam://rungameid/620`, `heroic heroic://launch…`), the
/// native package or the Flatpak, whichever is installed. Desktop sessions do not always register the scheme
/// handler (a Flatpak without its portal, a bare window manager), and then xdg-open opens nothing. False when no
/// client program is found: the caller falls back to the desktop's handler.
async fn open_with_linux_client(uri: &str) -> anyhow::Result<bool> {
    let programs: &[&str] = if uri.starts_with("steam:") {
        &["steam", "com.valvesoftware.Steam"]
    } else if uri.starts_with("heroic:") {
        &["heroic", "com.heroicgameslauncher.hgl"]
    } else {
        &[]
    };
    let env = process_env();
    for program in programs {
        let Some(file) = search_path(program, &env, None, None).await else {
            continue;
        };
        let file = file.to_string_lossy().into_owned();
        spawn_process(
            &file,
            &[uri.to_string()],
            &SpawnOptions {
                detached: true,
                stdio: SpawnStdio::Ignore,
                ..SpawnOptions::default()
            },
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// End a process and what it started (Linux). PlayOut spawns games detached, which makes each the leader of its own
/// process group, so signalling the group reaches the children; a pid that leads no group is signalled alone.
/// SIGTERM first, SIGKILL for what is still there two seconds later.
#[cfg(unix)]
async fn kill_tree_posix(pid: u32) -> anyhow::Result<()> {
    fn signal(pid: u32, sig: libc::c_int) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            // 0 and negative numbers address whole groups of PlayOut's own.
            return false;
        }
        let mut sent = false;
        for target in [-pid, pid] {
            // No such group or process: nothing to end there.
            // SAFETY: kill() takes plain integers and touches no memory of this process.
            if unsafe { libc::kill(target, sig) } == 0 {
                sent = true;
            }
        }
        sent
    }
    if !signal(pid, libc::SIGTERM) {
        return Ok(());
    }
    tokio::time::sleep(std::time::Duration::from_millis(2_000)).await;
    signal(pid, libc::SIGKILL);
    Ok(())
}

#[cfg(not(unix))]
async fn kill_tree_posix(_pid: u32) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Node's `spawn(file, args, options)`: the started process, or why it could not start. Must be called inside a
/// tokio runtime (a task follows the process until it exits).
pub fn spawn_process(
    file: &str,
    args: &[String],
    options: &SpawnOptions,
) -> Result<ChildProcess, SpawnError> {
    // A hidden start needs STARTUPINFO.wShowWindow, which the standard library does not set.
    #[cfg(windows)]
    if options.windows_hide {
        return hidden_spawn::spawn(file, args, options);
    }
    let mut command = tokio::process::Command::new(file);
    #[cfg(windows)]
    {
        if options.windows_verbatim_arguments {
            for arg in args {
                command.raw_arg(arg);
            }
        } else {
            command.args(args);
        }
        // What libuv sets for `detached` (the child gets no console and its own process group).
        if options.detached {
            command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
    }
    #[cfg(not(windows))]
    {
        command.args(args);
        // The child leads its own session (what libuv does for `detached`) and so its own process group: it outlives
        // PlayOut and the terminal PlayOut was started from, and kill_tree reaches what it starts.
        #[cfg(unix)]
        if options.detached {
            // SAFETY: the closure runs in the child between fork and exec and only calls setsid(), which is
            // async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
    }
    if let Some(cwd) = truthy(options.cwd.as_deref()) {
        command.current_dir(cwd);
    }
    if options.stdio == SpawnStdio::Ignore {
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    match command.spawn() {
        Ok(child) => Ok(ChildProcess::from_tokio(child)),
        Err(err) => Err(SpawnError::from_io(file, &err)),
    }
}

/// `windowsHide`: CreateProcessW with `wShowWindow = SW_HIDE`, as libuv starts such a process.
#[cfg(windows)]
mod hidden_spawn {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    use super::{
        quote_windows_arg, truthy, ChildProcess, SpawnError, SpawnOptions,
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS,
    };

    const CREATE_UNICODE_ENVIRONMENT: u32 = 0x0000_0400;
    const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
    const SW_HIDE: u16 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[repr(C)]
    struct StartupInfoW {
        cb: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_count_chars: u32,
        y_count_chars: u32,
        fill_attribute: u32,
        flags: u32,
        show_window: u16,
        cb_reserved2: u16,
        reserved2: *mut u8,
        std_input: *mut c_void,
        std_output: *mut c_void,
        std_error: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        process: *mut c_void,
        thread: *mut c_void,
        process_id: u32,
        thread_id: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateProcessW(
            application_name: *const u16,
            command_line: *mut u16,
            process_attributes: *mut c_void,
            thread_attributes: *mut c_void,
            inherit_handles: i32,
            creation_flags: u32,
            environment: *mut c_void,
            current_directory: *const u16,
            startup_info: *mut StartupInfoW,
            process_information: *mut ProcessInformation,
        ) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    fn wide(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// A process handle on its way to the thread that waits for it.
    struct ProcessHandle(*mut c_void);
    // SAFETY: a process handle is a number any thread of the process may use.
    unsafe impl Send for ProcessHandle {}

    pub(super) fn spawn(
        file: &str,
        args: &[String],
        options: &SpawnOptions,
    ) -> Result<ChildProcess, SpawnError> {
        if file.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
            return Err(SpawnError::new("EINVAL", format!("spawn {file} EINVAL")));
        }
        // The program and its arguments as one command line: quoted for CommandLineToArgvW, or as given when the
        // arguments are one command line already (the cmd.exe wrapper).
        let mut line = if options.windows_verbatim_arguments {
            file.to_string()
        } else {
            quote_windows_arg(file)
        };
        for arg in args {
            line.push(' ');
            if options.windows_verbatim_arguments {
                line.push_str(arg);
            } else {
                line.push_str(&quote_windows_arg(arg));
            }
        }
        let mut line = wide(&line);
        let cwd = truthy(options.cwd.as_deref()).map(wide);
        let mut flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        if options.detached {
            flags |= DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        }
        // SAFETY: both structures are plain data for which all-zero is the documented empty value.
        let mut startup: StartupInfoW = unsafe { std::mem::zeroed() };
        startup.cb = std::mem::size_of::<StartupInfoW>() as u32;
        startup.flags = STARTF_USESHOWWINDOW;
        startup.show_window = SW_HIDE;
        // SAFETY: as above.
        let mut info: ProcessInformation = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a live, NUL-terminated buffer or structure of this frame, or is null where
        // the call takes null (the environment and the handles are inherited from PlayOut).
        let created = unsafe {
            CreateProcessW(
                std::ptr::null(),
                line.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                flags,
                std::ptr::null_mut(),
                cwd.as_ref().map_or(std::ptr::null(), |cwd| cwd.as_ptr()),
                &mut startup,
                &mut info,
            )
        };
        if created == 0 {
            return Err(SpawnError::from_io(file, &std::io::Error::last_os_error()));
        }
        // SAFETY: the thread handle is ours and not needed.
        unsafe { CloseHandle(info.thread) };
        let child = ChildProcess::new(Some(info.process_id));
        let waiter = child.clone();
        let process = ProcessHandle(info.process);
        // A thread of its own: the wait lasts as long as the game runs, and must not hold the runtime's shutdown.
        // Without a thread to wait with (none could be started) the process runs all the same, and its end is found
        // by the tracker's pid poll; the handle then stays open until PlayOut ends.
        let _ = std::thread::Builder::new()
            .name("playout-game-exit".to_string())
            .spawn(move || {
                let process = process;
                let mut code: u32 = 0;
                // SAFETY: the handle is the one CreateProcessW gave, closed only here.
                let known = unsafe {
                    WaitForSingleObject(process.0, INFINITE);
                    let known = GetExitCodeProcess(process.0, &mut code) != 0;
                    CloseHandle(process.0);
                    known
                };
                waiter.emit_exit(known.then_some(code as i32), None);
            });
        Ok(child)
    }
}

// ---------------------------------------------------------------------------
// The launcher
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct EmulatorRun {
    emulator_id: String,
    pid: Option<u32>,
}

#[derive(Debug, Clone, Copy)]
struct EndedRun {
    at: i64,
    pid: Option<u32>,
}

/// One process stop() closes.
struct StopTarget {
    pid: u32,
    name: String,
}

impl StopTarget {
    fn label(&self) -> String {
        format!(
            "{} ({})",
            if self.name.is_empty() {
                "?"
            } else {
                &self.name
            },
            self.pid
        )
    }
}

struct LauncherInner {
    emulation: Arc<dyn EmulationService>,
    tracker: Arc<dyn LaunchTracker>,
    log: Logger,
    monitor: Option<ListNamesFn>,
    before_launch: Option<GameBeforeLaunchFn>,
    launch_blocked: Option<LaunchBlockedFn>,
    before_game_launch: Option<GameBeforeGameLaunchFn>,
    io: Arc<dyn LaunchIo>,
    /// Launches of a game still being started (a before-launch step can take a few seconds): a second Play gets the
    /// same result instead of starting the game twice.
    starting: Mutex<HashMap<String, Shared<BoxFuture<'static, LaunchResult>>>>,
    /// The emulator (and spawned process) of each emulator game PlayOut started, and when (and with which process)
    /// each emulator's last game ended.
    emulator_of_game: Mutex<HashMap<String, EmulatorRun>>,
    ended_at: Mutex<HashMap<String, EndedRun>>,
    unsubscribe: Mutex<Option<Unsubscribe>>,
}

/// What `create_game_launcher` returns: the launcher over one session tracker.
#[derive(Clone)]
pub struct GameLauncher {
    inner: Arc<LauncherInner>,
}

pub fn create_game_launcher(deps: GameLauncherDeps) -> GameLauncher {
    let inner = Arc::new(LauncherInner {
        emulation: deps.emulation,
        tracker: deps.tracker,
        log: deps.log,
        monitor: deps.monitor,
        before_launch: deps.before_launch,
        launch_blocked: deps.launch_blocked,
        before_game_launch: deps.before_game_launch,
        io: deps.io.unwrap_or_else(|| Arc::new(DefaultLaunchIo)),
        starting: Mutex::new(HashMap::new()),
        emulator_of_game: Mutex::new(HashMap::new()),
        ended_at: Mutex::new(HashMap::new()),
        unsubscribe: Mutex::new(None),
    });
    if let Some(events) = &deps.events {
        let weak = Arc::downgrade(&inner);
        let unsubscribe = events.on(
            PlayOutEventName::SessionEnded,
            move |event: &PlayOutEvent| {
                let (Some(inner), PlayOutEvent::SessionEnded(ended)) = (weak.upgrade(), event)
                else {
                    return;
                };
                let ran = inner.emulator_of_game.lock().get(&ended.game_id).cloned();
                if let Some(ran) = ran {
                    inner.ended_at.lock().insert(
                        ran.emulator_id,
                        EndedRun {
                            at: inner.io.now(),
                            pid: ran.pid,
                        },
                    );
                }
            },
        );
        *inner.unsubscribe.lock() = Some(unsubscribe);
    }
    GameLauncher { inner }
}

impl LauncherInner {
    /// `Battle.net.exe --exec="launch <code>"` is dropped when the client is not running yet (it only starts the
    /// client), so the client is started first and the command is sent once it has settled.
    async fn ensure_battlenet_client(&self, game: &Game) -> anyhow::Result<()> {
        let extra = game.extra.as_ref();
        let client_path = extra
            .and_then(|extra| extra.get("clientPath"))
            .and_then(Value::as_str);
        let (Some(monitor), Some(client_path)) = (&self.monitor, client_path) else {
            return Ok(());
        };
        if game.source != SourceId::Battlenet
            || extra.and_then(|extra| extra.get("launchesViaClient")) != Some(&Value::Bool(true))
        {
            return Ok(());
        }
        let count = || async {
            let list = monitor().await?;
            anyhow::Ok(find_by_names(&list, &["Battle.net"]).len())
        };
        if count().await? > 0 {
            return Ok(());
        }
        self.log.info(format!(
            "starting the Battle.net client ({client_path}) before {}",
            game.title
        ));
        // The launch command sent afterwards spawns the same executable and reports the real LaunchError.
        if let Err(err) = self.io.spawn(
            client_path,
            &[],
            &SpawnOptions {
                cwd: Some(dirname(client_path)),
                detached: true,
                stdio: SpawnStdio::Ignore,
                ..SpawnOptions::default()
            },
        ) {
            self.log.warn(format!(
                "could not start the Battle.net client ({client_path}): {}",
                err.message
            ));
            return Ok(());
        }
        let deadline = self.io.now() + BATTLENET_START_TIMEOUT_MS;
        while self.io.now() < deadline {
            self.io.sleep(BATTLENET_POLL_MS).await;
            if count().await? >= BATTLENET_READY_PROCESSES {
                self.io.sleep(BATTLENET_SETTLE_MS).await;
                return Ok(());
            }
        }
        self.log.warn(
            "the Battle.net client did not come up in time; sending the launch command anyway",
        );
        Ok(())
    }

    /// The launch option a launch starts and the game as started with it (shared launch_options). Emulator games
    /// and a picked emulator never use launch options; an unknown option id refuses the launch.
    fn choose_run(
        &self,
        game: &Game,
        options: Option<&LaunchOptions>,
    ) -> Result<(Game, ResolvedLaunchOption), LaunchError> {
        let picked_emulator = truthy(options.and_then(|o| o.emulator_id.as_deref())).is_some();
        if matches!(game.launch, LaunchSpec::Emulator { .. }) || picked_emulator {
            let first = resolve_launch_options(game)
                .into_iter()
                .next()
                .ok_or_else(|| {
                    failed(t_main(
                        "mainLauncher.optionGone",
                        Some(&translate_vars! { "title" => game.title.as_str() }),
                    ))
                })?;
            return Ok((game.clone(), first));
        }
        let ask = ChosenOptionOptions {
            launch_option_id: options.and_then(|o| o.launch_option_id.clone()),
        };
        let chosen = chosen_option(game, &ask).map_err(|_| {
            failed(t_main(
                "mainLauncher.optionGone",
                Some(&translate_vars! { "title" => game.title.as_str() }),
            ))
        })?;
        let streamed = options.and_then(|o| o.streamed) == Some(true);
        Ok((
            game_with_option(game, &chosen, LaunchContext { streamed }),
            chosen,
        ))
    }

    /// Start a game's tool: no play session, no PC saves step, the running game keeps running.
    async fn start_tool(&self, game: Game, chosen: ResolvedLaunchOption) -> LaunchResult {
        let name = chosen.name.clone().unwrap_or_else(|| chosen.id.clone());
        let plan = match plan_launch(&game, None, self.emulation.as_ref(), &self.log).await {
            Ok(plan) => plan,
            Err(error) => {
                self.log.warn(format!(
                    "cannot start tool {name} of {}: {}: {}",
                    game.title, error.kind, error.message
                ));
                return refused(error);
            }
        };
        self.log
            .info(format!("starting tool {name} of {}", game.title));
        match self.run_tool(&name, &plan).await {
            Ok(result) => result,
            Err(err) => {
                let message = error_text(&err);
                self.log
                    .error(format!("tool {name} of {} failed: {message}", game.title));
                refused(failed(t_main(
                    "mainLauncher.toolFailed",
                    Some(&translate_vars! { "name" => name.as_str(), "error" => message }),
                )))
            }
        }
    }

    /// The part of start_tool whose failures become "the tool failed: <why>".
    async fn run_tool(&self, name: &str, plan: &LaunchPlan) -> anyhow::Result<LaunchResult> {
        match plan {
            LaunchPlan::Uri { uri } => self.io.open_external(uri).await?,
            LaunchPlan::Spawn(plan) => {
                let resolved = match resolve_shortcut(self.io.as_ref(), plan, &self.log).await {
                    Ok(resolved) => resolved,
                    Err(error) => return Ok(refused(error)),
                };
                let command = match build_spawn_command(&resolved.file, &resolved.args) {
                    Ok(command) => command,
                    Err(error) => return Ok(refused(error)),
                };
                if let Err(err) = spawn_detached(
                    self.io.as_ref(),
                    &command,
                    resolved.cwd.as_deref(),
                    plan.hide_window,
                    &self.log,
                ) {
                    if !needs_elevation(&err, &command) {
                        return Err(err.into());
                    }
                    if let Err(detail) =
                        start_elevated(self.io.as_ref(), &resolved, plan.hide_window).await
                    {
                        // PORT-NOTE: TS wrote `detail ?? elevationFailed`, which an empty detail never reached; the
                        // general line is shown for one, as launch_now does.
                        let error = if detail.is_empty() {
                            t_main(
                                "mainLauncher.elevationFailed",
                                Some(&translate_vars! { "title" => name }),
                            )
                        } else {
                            detail
                        };
                        return Ok(refused(failed(t_main(
                            "mainLauncher.toolFailed",
                            Some(&translate_vars! { "name" => name, "error" => error }),
                        ))));
                    }
                }
            }
        }
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: None,
        })
    }

    async fn launch_now(
        &self,
        game: Game,
        chosen: ResolvedLaunchOption,
        options: Option<LaunchOptions>,
    ) -> LaunchResult {
        let plan_options = PlanLaunchOptions {
            emulator_id: options.as_ref().and_then(|o| o.emulator_id.clone()),
        };
        let plan = match plan_launch(
            &game,
            options.as_ref().map(|_| &plan_options),
            self.emulation.as_ref(),
            &self.log,
        )
        .await
        {
            Ok(plan) => plan,
            Err(error) => {
                self.log.warn(format!(
                    "cannot launch {}: {}: {}",
                    game.title, error.kind, error.message
                ));
                return refused(error);
            }
        };
        if chosen.id != DEFAULT_OPTION_ID {
            self.log.info(format!(
                "{}: starting launch option {} ({})",
                game.title,
                chosen.name.as_deref().unwrap_or(&chosen.id),
                chosen.id
            ));
        }
        let streamed = options.as_ref().and_then(|o| o.streamed) == Some(true);
        if let Some(before_game_launch) = &self.before_game_launch {
            let answer = before_game_launch(&game, BeforeGameLaunchOptions { streamed }).await;
            let refusal = match answer {
                Ok(refusal) => refusal,
                Err(err) => {
                    self.log.warn(format!(
                        "before-launch step for {} failed: {}",
                        game.title,
                        error_text(&err)
                    ));
                    None
                }
            };
            if let Some(refusal) = refusal {
                self.log.warn(format!(
                    "cannot launch {}: {}: {}",
                    game.title, refusal.kind, refusal.message
                ));
                return refused(refusal);
            }
        }
        if let LaunchPlan::Spawn(spawn) = &plan {
            // PORT-NOTE: in TS a process list that failed here rejected the launch's promise (the call sits
            // outside its try); a launch cannot fail that way here, so it is refused with the same wording as any
            // other start that failed. Nothing was touched yet: the running session stays.
            if let Err(err) = self.ensure_battlenet_client(&game).await {
                let message = error_text(&err);
                self.log
                    .error(format!("launch of {} failed: {message}", game.title));
                return refused(failed(t_main(
                    "mainLauncher.couldNotStart",
                    Some(&translate_vars! { "title" => game.title.as_str(), "error" => message }),
                )));
            }
            if let (Some(emulator_id), Some(before_launch)) =
                (truthy(spawn.emulator_id.as_deref()), &self.before_launch)
            {
                let ended = self.ended_at.lock().get(emulator_id).copied();
                let context = match ended {
                    None => BeforeLaunchContext::default(),
                    Some(ended) => BeforeLaunchContext {
                        ended_ms_ago: Some(self.io.now() - ended.at),
                        pid: ended.pid,
                    },
                };
                let step = before_launch(
                    emulator_id,
                    Path::new(&spawn.file),
                    spawn.rom.as_deref(),
                    Some(context),
                );
                if let Err(err) = step.await {
                    self.log.warn(format!(
                        "before-launch step for {emulator_id} failed: {}",
                        error_text(&err)
                    ));
                }
            }
        }

        // One game at a time: the running session ends before the next game starts. A trackable launch keeps the
        // window minimized for its own session and restores it at the end; a failed launch restores it below.
        let had_previous = self.tracker.current().is_some();
        if had_previous {
            self.tracker.end(Some(EndOptions {
                restore: Some(false),
                reason: Some(format!("replaced by {}", game.title)),
            }));
        }

        match self
            .start_planned(&game, &chosen, &plan, had_previous)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                let message = error_text(&err);
                self.fail(
                    &game,
                    had_previous,
                    failed(t_main(
                        "mainLauncher.couldNotStart",
                        Some(
                            &translate_vars! { "title" => game.title.as_str(), "error" => message },
                        ),
                    )),
                )
            }
        }
    }

    fn fail(&self, game: &Game, had_previous: bool, error: LaunchError) -> LaunchResult {
        self.log.error(format!(
            "launch of {} failed: {}",
            game.title, error.message
        ));
        if had_previous {
            self.tracker.restore_window();
        }
        refused(error)
    }

    /// Execute a plan and begin its session. A failure (`Err`) becomes "Could not start <title>: <why>".
    async fn start_planned(
        &self,
        game: &Game,
        chosen: &ResolvedLaunchOption,
        plan: &LaunchPlan,
        had_previous: bool,
    ) -> anyhow::Result<LaunchResult> {
        let mut child: Option<ChildProcess> = None;
        let mut pid: Option<u32> = None;
        let mut spawned_at: Option<i64> = None;
        // The program started, for the in-game overlay's gate (uwp: the option's or game's exe; uri: unknown).
        let mut launched_exe: Option<String> = if matches!(game.launch, LaunchSpec::Uwp { .. }) {
            option_exe(chosen).or_else(|| game.exe_path.clone())
        } else {
            None
        };
        match plan {
            LaunchPlan::Uri { uri } => {
                self.log.info(format!("launching {}: {uri}", game.title));
                self.io.open_external(uri).await?;
            }
            LaunchPlan::Spawn(spawn) => {
                let resolved = match resolve_shortcut(self.io.as_ref(), spawn, &self.log).await {
                    Ok(resolved) => resolved,
                    Err(error) => return Ok(self.fail(game, had_previous, error)),
                };
                let command = match build_spawn_command(&resolved.file, &resolved.args) {
                    Ok(command) => command,
                    Err(error) => return Ok(self.fail(game, had_previous, error)),
                };
                // Only a launch option's own program: the default entry may start a store client (GOG Galaxy,
                // Battle.net), whose folder must never count as the game's (the in-game overlay's gate judges the
                // game's own exe then).
                if matches!(game.launch, LaunchSpec::Exec { .. }) && chosen.id != DEFAULT_OPTION_ID
                {
                    launched_exe = Some(resolved.file.clone());
                }
                self.log.info(format!(
                    "launching {}: {} {} (cwd {})",
                    game.title,
                    command.file,
                    command.args.join(" "),
                    resolved.cwd.as_deref().unwrap_or("inherited")
                ));
                spawned_at = Some(self.io.now());
                match spawn_detached(
                    self.io.as_ref(),
                    &command,
                    resolved.cwd.as_deref(),
                    spawn.hide_window,
                    &self.log,
                ) {
                    Ok(spawned) => child = Some(spawned),
                    Err(err) => {
                        if !needs_elevation(&err, &command) {
                            return Err(err.into());
                        }
                        self.log.info(format!(
                            "{} needs elevation; launching {} elevated (UAC)",
                            resolved.file, game.title
                        ));
                        match start_elevated(self.io.as_ref(), &resolved, spawn.hide_window).await {
                            Ok(elevated) => pid = Some(elevated),
                            Err(detail) => {
                                let message = if detail.is_empty() {
                                    t_main(
                                        "mainLauncher.elevationFailed",
                                        Some(&translate_vars! { "title" => game.title.as_str() }),
                                    )
                                } else {
                                    t_main(
                                        "mainLauncher.elevationFailedWhy",
                                        Some(&translate_vars! {
                                            "title" => game.title.as_str(),
                                            "detail" => detail,
                                        }),
                                    )
                                };
                                return Ok(self.fail(game, had_previous, failed(message)));
                            }
                        }
                    }
                }
            }
        }
        let spawn = match plan {
            LaunchPlan::Spawn(spawn) => Some(spawn),
            LaunchPlan::Uri { .. } => None,
        };
        match spawn.and_then(|spawn| truthy(spawn.emulator_id.as_deref())) {
            Some(emulator_id) => {
                let spawned = child.as_ref().and_then(ChildProcess::pid).or(pid);
                self.emulator_of_game.lock().insert(
                    game.id.clone(),
                    EmulatorRun {
                        emulator_id: emulator_id.to_string(),
                        pid: spawned,
                    },
                );
                // This emulator runs a game again: an earlier end no longer means one of its processes is closing.
                self.ended_at.lock().remove(emulator_id);
            }
            None => {
                self.emulator_of_game.lock().remove(&game.id);
            }
        }
        let session = self.tracker.start(TrackedLaunch {
            game: game.clone(),
            child,
            pid,
            spawned_at,
            run_in_background: spawn.is_some_and(|spawn| spawn.run_in_background).into(),
            // An emulator comes up in front first, then PlayOut minimizes (store and Steam launches: at once, as
            // before).
            wait_for_window: (spawn.is_some()
                && matches!(game.launch, LaunchSpec::Emulator { .. }))
            .into(),
            handoff_dir: spawn
                .and_then(|spawn| spawn.handoff_dir.clone())
                .map(Into::into),
            launched: Some(LaunchedOption {
                option_id: chosen.id.clone(),
                exe: launched_exe.filter(|exe| !exe.is_empty()),
            }),
        });
        Ok(LaunchResult {
            ok: true,
            error: None,
            started_at: Some(session.started_at.clone()),
        })
    }

    /// The session's processes minus protected ones; None when the process list failed.
    async fn list_game_processes(&self) -> Option<Vec<StopTarget>> {
        match self.tracker.game_processes().await {
            Ok(list) => Some(
                list.into_iter()
                    .filter(|p| !is_protected_process(i64::from(p.pid), &p.name, p.path.as_deref()))
                    .map(|p| StopTarget {
                        pid: p.pid as _,
                        name: p.name,
                    })
                    .collect(),
            ),
            Err(err) => {
                self.log.warn(format!(
                    "could not list the game's processes: {}",
                    error_text(&err)
                ));
                None
            }
        }
    }
}

impl GameLauncher {
    /// Start the game, begin a session, and track it according to game.tracking.
    pub async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        let inner = &self.inner;
        let (run, chosen) = match inner.choose_run(game, options.as_ref()) {
            Ok(picked) => picked,
            Err(error) => {
                inner
                    .log
                    .warn(format!("cannot launch {}: {}", game.title, error.message));
                return refused(error);
            }
        };
        // A tool (a config utility, an editor) may start while the game runs or is being changed.
        if chosen.is_play {
            let blocked = inner
                .launch_blocked
                .as_ref()
                .and_then(|launch_blocked| launch_blocked(game))
                .filter(|reason| !reason.is_empty());
            if let Some(blocked) = blocked {
                inner
                    .log
                    .warn(format!("cannot launch {}: {blocked}", game.title));
                return refused(failed(blocked));
            }
        }
        let key = if chosen.is_play {
            game.id.clone()
        } else {
            format!("{}#{}", game.id, chosen.id)
        };
        let result = {
            let mut starting = inner.starting.lock();
            match starting.get(&key) {
                Some(pending) => {
                    inner
                        .log
                        .info(format!("{} is already starting", game.title));
                    pending.clone()
                }
                None => {
                    let inner = Arc::clone(inner);
                    let started_key = key.clone();
                    let result = async move {
                        let started = crate::main_process::catch_panic_async(async {
                            if chosen.is_play {
                                inner.launch_now(run, chosen, options).await
                            } else {
                                inner.start_tool(run, chosen).await
                            }
                        })
                        .await;
                        inner.starting.lock().remove(&started_key);
                        // PORT-NOTE: what the original's launch threw reached the UI as a failed call; here every
                        // caller gets it as a failed launch.
                        started.unwrap_or_else(|panic| {
                            let text = panic_text(&*panic);
                            inner.log.error(format!("a launch broke off: {text}"));
                            refused(failed(text))
                        })
                    }
                    .boxed()
                    .shared();
                    starting.insert(key, result.clone());
                    keep_running(&result);
                    result
                }
            }
        };
        result.await
    }

    /// Close the game of the running session: see [`LauncherService::stop`].
    pub async fn stop(&self, game_id: &str) -> bool {
        let launcher = self.clone();
        let game_id = game_id.to_string();
        let result = async move {
            let stopped = crate::main_process::catch_panic_async(launcher.stop_now(&game_id)).await;
            stopped.unwrap_or_else(|panic| {
                launcher.inner.log.error(format!(
                    "closing the game broke off: {}",
                    panic_text(&*panic)
                ));
                false
            })
        }
        .boxed()
        .shared();
        keep_running(&result);
        result.await
    }

    async fn stop_now(&self, game_id: &str) -> bool {
        let inner = &self.inner;
        let Some(session) = inner.tracker.current() else {
            return true;
        };
        if session.game_id != game_id {
            return true;
        }
        let same = || {
            inner.tracker.current().is_some_and(|now| {
                now.game_id == session.game_id && now.started_at == session.started_at
            })
        };
        // Without a process list the spawned pid is still known, and taskkill /T reaches its children by itself.
        let targets = match inner.list_game_processes().await {
            Some(targets) => targets,
            None => session
                .pid
                .filter(|pid| *pid != 0)
                .map(|pid| StopTarget {
                    pid: pid as _,
                    name: String::new(),
                })
                .into_iter()
                .collect(),
        };
        if !same() {
            return true;
        }
        let listed = targets
            .iter()
            .map(StopTarget::label)
            .collect::<Vec<_>>()
            .join(", ");
        inner.log.info(format!(
            "stopping {game_id}: {}",
            if listed.is_empty() {
                "no processes found"
            } else {
                &listed
            }
        ));
        // taskkill /T on a parent also takes the children, so a child that is gone by its turn is not an error.
        futures::future::join_all(targets.iter().map(|p| async move {
            if let Err(err) = inner.io.kill_tree(p.pid).await {
                inner.log.warn(format!(
                    "could not close {}: {}",
                    p.label(),
                    error_text(&err)
                ));
            }
        }))
        .await;
        let deadline = inner.io.now() + STOP_TIMEOUT_MS;
        loop {
            if !same() {
                return true;
            }
            let left = inner.list_game_processes().await;
            if !same() {
                return true;
            }
            if left.as_ref().is_some_and(Vec::is_empty) {
                inner.tracker.end(Some(EndOptions {
                    restore: None,
                    reason: Some("stopped on request".to_string()),
                }));
                return true;
            }
            if inner.io.now() >= deadline {
                // The session stays: it ends by itself (poll, linger or grace) once the game really exits.
                let what = match &left {
                    Some(left) => left
                        .iter()
                        .map(StopTarget::label)
                        .collect::<Vec<_>>()
                        .join(", "),
                    None => "unknown".to_string(),
                };
                inner
                    .log
                    .warn(format!("{game_id} may still be running after stop: {what}"));
                return false;
            }
            inner.io.sleep(STOP_POLL_MS).await;
        }
    }

    /// Track a game started some other way: see [`LauncherService::track`].
    pub fn track(&self, game: &Game, child: ChildProcess, options: Option<TrackOptions>) {
        let inner = &self.inner;
        let options = options.unwrap_or_default();
        // Not an emulator session: its end must not count as an emulator's.
        inner.emulator_of_game.lock().remove(&game.id);
        if inner.tracker.current().is_some() {
            inner.tracker.end(Some(EndOptions {
                restore: Some(false),
                reason: Some(format!(
                    "replaced by {} ({})",
                    game.title,
                    options
                        .reason
                        .as_deref()
                        .unwrap_or("started outside the launcher")
                )),
            }));
        }
        let handoff_dir = safe_handoff_dir(
            options
                .handoff_dir
                .as_ref()
                .map(|dir| dir.to_string_lossy())
                .as_deref(),
        );
        let mut tracked = game.clone();
        tracked.tracking = TrackingSpec::Spawned;
        inner.tracker.start(TrackedLaunch {
            game: tracked,
            child: Some(child),
            pid: None,
            spawned_at: Some(inner.io.now()),
            run_in_background: Default::default(),
            wait_for_window: Default::default(),
            handoff_dir: handoff_dir.map(Into::into),
            launched: options.launched,
        });
    }

    pub fn running(&self) -> Option<RunningGame> {
        let current = self.inner.tracker.current()?;
        Some(RunningGame {
            game_id: current.game_id.clone(),
            started_at: current.started_at.clone(),
            pid: current.pid,
            launch_option_id: current.launch_option_id.clone().filter(|id| !id.is_empty()),
            launched_exe: current.launched_exe.clone().filter(|exe| !exe.is_empty()),
        })
    }

    /// The live processes the running session counts as the game; empty without a session.
    pub async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(self
            .inner
            .tracker
            .game_processes()
            .await?
            .into_iter()
            .map(|p| GameProcess {
                pid: p.pid as _,
                name: p.name,
            })
            .collect())
    }

    /// Stop listening for session ends and close any open session (used on app quit).
    pub fn dispose(&self) {
        if let Some(unsubscribe) = self.inner.unsubscribe.lock().take() {
            unsubscribe();
        }
        self.inner.tracker.dispose();
    }
}

#[async_trait]
impl LauncherService for GameLauncher {
    async fn launch(&self, game: &Game, options: Option<LaunchOptions>) -> LaunchResult {
        GameLauncher::launch(self, game, options).await
    }

    fn running(&self) -> Option<RunningGame> {
        GameLauncher::running(self)
    }

    fn track(&self, game: &Game, child: ChildProcess, options: Option<TrackOptions>) {
        GameLauncher::track(self, game, child, options)
    }

    async fn stop(&self, game_id: &str) -> bool {
        GameLauncher::stop(self, game_id).await
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        GameLauncher::game_processes(self).await
    }

    fn dispose(&self) {
        GameLauncher::dispose(self)
    }
}

/// The options of [`plan_launch`] (TS: the inline `{ emulatorId? }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanLaunchOptions {
    pub emulator_id: Option<String>,
}

/// Resolve the LaunchSpec into a concrete command and check that everything it needs exists.
pub async fn plan_launch(
    game: &Game,
    options: Option<&PlanLaunchOptions>,
    emulation: &dyn EmulationService,
    log: &Logger,
) -> LaunchPlanResult {
    match &game.launch {
        LaunchSpec::Uri { uri } => {
            if !is_allowed_launch_uri(uri) {
                let message = match uri_scheme(uri) {
                    Some(scheme) => t_main(
                        "mainLauncher.badScheme",
                        Some(
                            &translate_vars! { "title" => game.title.as_str(), "scheme" => scheme },
                        ),
                    ),
                    None => t_main(
                        "mainLauncher.noLink",
                        Some(&translate_vars! { "title" => game.title.as_str() }),
                    ),
                };
                return Err(failed(message));
            }
            Ok(LaunchPlan::Uri { uri: uri.clone() })
        }

        LaunchSpec::Exec { file, args, cwd } => {
            if !is_file(file).await {
                return Err(file_missing(Missing::Executable, file));
            }
            let mut all_args = args.clone();
            all_args.extend(tokenize_args(
                game.user.extra_args.as_deref().unwrap_or_default(),
            ));
            let own_dir = dirname(file);
            Ok(LaunchPlan::Spawn(SpawnPlan {
                file: file.clone(),
                args: all_args,
                cwd: Some(resolve_cwd(cwd.as_deref(), file, log).await),
                hide_window: false,
                run_in_background: false,
                handoff_dir: safe_handoff_dir(Some(
                    game.install_dir.as_deref().unwrap_or(&own_dir),
                )),
                emulator_id: None,
                rom: None,
            }))
        }

        LaunchSpec::Emulator { rom_path, .. } => {
            let emulator_id = options
                .and_then(|o| o.emulator_id.as_deref())
                .or(game.user.emulator_id.as_deref());
            let resolved = emulation.resolve_launch(game, emulator_id).await?;
            if !is_file(&resolved.file).await {
                return Err(file_missing(Missing::Emulator, &resolved.file));
            }
            let rom = game.rom_path.as_deref().unwrap_or(rom_path);
            // A ROM may be a directory for systems with dirExtensions (.ps3, .wiiu), so only existence is checked.
            if !rom.is_empty() && !path_exists(rom).await {
                return Err(file_missing(Missing::Rom, rom));
            }
            Ok(LaunchPlan::Spawn(SpawnPlan {
                cwd: Some(resolve_cwd(resolved.cwd.as_deref(), &resolved.file, log).await),
                hide_window: resolved.hide_window,
                run_in_background: resolved.run_in_background,
                handoff_dir: safe_handoff_dir(Some(&dirname(&resolved.file))),
                emulator_id: resolved.emulator_id.filter(|id| !id.is_empty()),
                rom: truthy(Some(rom)).map(str::to_string),
                file: resolved.file,
                args: resolved.args,
            }))
        }

        LaunchSpec::Uwp { aumid } => Ok(LaunchPlan::Spawn(SpawnPlan {
            file: "explorer.exe".to_string(),
            args: vec![format!("shell:AppsFolder\\{aumid}")],
            cwd: None,
            hide_window: false,
            run_in_background: false,
            handoff_dir: None,
            emulator_id: None,
            rom: None,
        })),
    }
}

/// What file_missing reports as missing.
enum Missing {
    Executable,
    Emulator,
    Rom,
}

fn file_missing(what: Missing, path: &str) -> LaunchError {
    let key = match what {
        Missing::Executable => "mainLauncher.executableMissing",
        Missing::Emulator => "mainLauncher.emulatorMissing",
        Missing::Rom => "mainLauncher.romMissing",
    };
    LaunchError {
        kind: LaunchErrorKind::FileMissing,
        message: t_main(key, Some(&translate_vars! { "path" => path })),
        emulator_id: None,
        core_file: None,
    }
}

static DRIVE_ALONE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]:$").expect("static regex"));
static DRIVE_FOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]:\\").expect("static regex"));

/// A directory is only evidence of "the game is still running" when it belongs to that game. Windows, drive roots
/// and the Program Files / profile roots host unrelated user-session processes (conhost, RuntimeBroker, ...),
/// so a hand-off watch there would never end the session.
pub fn safe_handoff_dir(dir: Option<&str>) -> Option<String> {
    let dir = truthy(dir)?;
    let norm = normalize_path(dir);
    if DRIVE_ALONE.is_match(&norm) || !DRIVE_FOLDER.is_match(&norm) {
        return None;
    }
    let folders = known_folders();
    let system_root = system_root();
    if norm == normalize_path(&system_root) || is_inside(&system_root, dir) {
        return None;
    }
    let users = under_drive(&folders.system_drive, "Users");
    let roots = [
        normalize_path(&folders.program_files),
        normalize_path(&folders.program_files_x86),
        normalize_path(&folders.program_data),
        normalize_path(&folders.user_profile),
        normalize_path(&folders.app_data),
        normalize_path(&folders.local_app_data),
        normalize_path(&folders.public_dir),
        normalize_path(&users),
    ];
    if roots.iter().any(|root| *root == norm) {
        None
    } else {
        Some(dir.to_string())
    }
}

/// `process.ppid`: the process that started PlayOut; None when the system does not say.
fn parent_process_id() -> Option<u32> {
    static PARENT: LazyLock<Option<u32>> = LazyLock::new(read_parent_process_id);
    *PARENT
}

#[cfg(unix)]
fn read_parent_process_id() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

/// Windows keeps the creator's pid in the process list (a ToolHelp snapshot), nowhere handier.
#[cfg(windows)]
fn read_parent_process_id() -> Option<u32> {
    use std::ffi::c_void;

    const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry32W {
        size: u32,
        usage: u32,
        process_id: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_process_id: u32,
        priority_class_base: i32,
        flags: u32,
        exe_file: [u16; MAX_PATH],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry32W) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    let own = std::process::id();
    // SAFETY: the snapshot handle is checked, used with a correctly sized entry and closed; the entry is plain
    // data for which all-zero is valid.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        // INVALID_HANDLE_VALUE
        if snapshot.is_null() || snapshot as isize == -1 {
            return None;
        }
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut parent = None;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            if entry.process_id == own {
                parent = Some(entry.parent_process_id);
                break;
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        parent
    }
}

#[cfg(not(any(unix, windows)))]
fn read_parent_process_id() -> Option<u32> {
    None
}

/// True for a process stop() must leave alone: PlayOut itself, Windows' own processes and the shell.
///
/// PORT-NOTE: TS took `Pick<ProcessInfo, 'pid' | 'name' | 'path'>`; the three fields are the parameters here.
pub fn is_protected_process(pid: i64, name: &str, path: Option<&str>) -> bool {
    if pid <= 4
        || pid == i64::from(std::process::id())
        || parent_process_id().is_some_and(|parent| pid == i64::from(parent))
    {
        return true;
    }
    if PROTECTED_PROCESS_NAMES.contains(&normalize_process_name(path.unwrap_or(name)).as_str()) {
        return true;
    }
    let Some(path) = truthy(path) else {
        return false;
    };
    is_inside(system_root(), path)
}

/// The requested working directory when it exists, else the executable's folder.
async fn resolve_cwd(cwd: Option<&str>, file: &str, log: &Logger) -> String {
    if let Some(cwd) = truthy(cwd) {
        if is_directory(cwd).await {
            return cwd.to_string();
        }
        log.warn(format!(
            "working directory {cwd} does not exist; using the executable's folder"
        ));
    }
    dirname(file)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnCommand {
    pub file: String,
    pub args: Vec<String>,
    /// True when `args` is already one quoted command line (cmd.exe wrapper).
    pub verbatim: bool,
}

/// PORT-NOTE: the TS union `SpawnCommand | { error: LaunchError }` is a `Result` here.
pub type SpawnCommandResult = Result<SpawnCommand, LaunchError>;

/// The spawn target after shortcut resolution: file, argv and working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnTarget {
    file: String,
    args: Vec<String>,
    cwd: Option<String>,
}

/// Node refuses to spawn .bat/.cmd files directly (CVE-2024-27980), so those go through `cmd.exe /d /s /c` with a
/// command line quoted for cmd (`quote_cmd_arg`), never for CreateProcess: cmd has no backslash escaping and reads
/// `& | < > ^` in a bare token as operators, so every token is double-quoted (inside quotes cmd takes those
/// literally) and tokens cmd would still interpret (`"`, `%`, line breaks) are refused. `/V:OFF` keeps `!` inert.
/// A .lnk that could not be resolved (`resolve_shortcut`) is handed to `start ""` under the same rules. Everything
/// else spawns as given, quoted for CommandLineToArgvW.
pub fn build_spawn_command(file: &str, args: &[String]) -> SpawnCommandResult {
    let ext = extname(file).to_lowercase();
    if ext != ".bat" && ext != ".cmd" && ext != ".lnk" {
        return Ok(SpawnCommand {
            file: file.to_string(),
            args: args.to_vec(),
            verbatim: false,
        });
    }
    let comspec = env_value("ComSpec").unwrap_or_else(|| "cmd.exe".to_string());
    let mut quoted: Vec<String> = Vec::with_capacity(args.len() + 1);
    for token in std::iter::once(file).chain(args.iter().map(String::as_str)) {
        match quote_cmd_arg(token) {
            Some(q) => quoted.push(q),
            None => {
                return Err(failed(t_main(
                    "mainLauncher.unsafeArgument",
                    Some(&translate_vars! { "file" => file, "argument" => token }),
                )))
            }
        }
    }
    // `start ""` (empty window title) resolves the shortcut's target and arguments like a double-click would.
    let line = if ext == ".lnk" {
        format!("start \"\" {}", quoted.join(" "))
    } else {
        quoted.join(" ")
    };
    // /s makes cmd strip exactly the outer quotes of the command and keep every inner quote.
    Ok(SpawnCommand {
        file: comspec,
        args: vec![
            "/d".to_string(),
            "/s".to_string(),
            "/V:OFF".to_string(),
            "/c".to_string(),
            format!("\"{line}\""),
        ],
        verbatim: true,
    })
}

/// Quote one token for a cmd.exe command line: always double-quoted (cmd does not interpret `& | < > ^ ( )` inside
/// quotes, and a batch file receives the quotes as part of `%1`, which is how arguments normally arrive). Returns
/// None for a token that cannot be made safe: a `"` would end the quoting, `%` expands even inside quotes
/// (`%VAR%`), and a line break ends the command.
pub fn quote_cmd_arg(arg: &str) -> Option<String> {
    if arg.contains(['"', '%', '\r', '\n', '\0']) {
        return None;
    }
    Some(format!("\"{arg}\""))
}

/// Resolve a .lnk through the shell so the target is spawned directly (a shortcut to a .bat still gets the cmd
/// rules through build_spawn_command). When the shortcut cannot be read, the plan is returned unchanged and
/// build_spawn_command falls back to `start ""`.
async fn resolve_shortcut(
    io: &dyn LaunchIo,
    plan: &SpawnPlan,
    log: &Logger,
) -> Result<SpawnTarget, LaunchError> {
    let unchanged = || SpawnTarget {
        file: plan.file.clone(),
        args: plan.args.clone(),
        cwd: plan.cwd.clone(),
    };
    let file = plan.file.as_str();
    if extname(file).to_lowercase() != ".lnk" {
        return Ok(unchanged());
    }
    let link = match io.read_shortcut_link(file).await {
        Ok(link) => link,
        Err(err) => {
            log.warn(format!(
                "could not read shortcut {file}: {}; starting it through the shell",
                error_text(&err)
            ));
            return Ok(unchanged());
        }
    };
    let target = js_trim(&link.target);
    if target.is_empty() {
        return Err(LaunchError {
            kind: LaunchErrorKind::FileMissing,
            message: t_main(
                "mainLauncher.shortcutNoTarget",
                Some(&translate_vars! { "file" => file }),
            ),
            emulator_id: None,
            core_file: None,
        });
    }
    if extname(target).to_lowercase() == ".lnk" {
        return Err(failed(t_main(
            "mainLauncher.shortcutChain",
            Some(&translate_vars! { "file" => file }),
        )));
    }
    if !is_file(target).await {
        return Err(LaunchError {
            kind: LaunchErrorKind::FileMissing,
            message: t_main(
                "mainLauncher.shortcutTargetMissing",
                Some(&translate_vars! { "file" => target }),
            ),
            emulator_id: None,
            core_file: None,
        });
    }
    let link_cwd = js_trim(link.cwd.as_deref().unwrap_or_default());
    let mut args = tokenize_args(link.args.as_deref().unwrap_or_default());
    args.extend(plan.args.iter().cloned());
    let cwd = if !link_cwd.is_empty() && is_directory(link_cwd).await {
        link_cwd.to_string()
    } else {
        match truthy(plan.cwd.as_deref()) {
            Some(cwd) => cwd.to_string(),
            None => dirname(target),
        }
    };
    Ok(SpawnTarget {
        file: target.to_string(),
        args,
        cwd: Some(cwd),
    })
}

/// Start the command detached from PlayOut: the game outlives the launcher and never shares its streams.
///
/// PORT-NOTE: Node handed out the child at once and reported `'spawn'` or `'error'` later; `LaunchIo::spawn`
/// answers with one or the other, so nothing is awaited here. NOT-PORTED: `child.unref()` has no counterpart: nothing of a
/// spawned process keeps PlayOut from ending.
fn spawn_detached(
    io: &dyn LaunchIo,
    command: &SpawnCommand,
    cwd: Option<&str>,
    hide_window: bool,
    log: &Logger,
) -> Result<ChildProcess, SpawnError> {
    let spawned = io.spawn(
        &command.file,
        &command.args,
        &SpawnOptions {
            cwd: cwd.map(str::to_string),
            detached: true,
            stdio: SpawnStdio::Ignore,
            windows_hide: hide_window,
            windows_verbatim_arguments: command.verbatim,
        },
    );
    match spawned {
        Ok(child) => {
            log.debug(format!(
                "spawned pid {}",
                child
                    .pid()
                    .map_or_else(|| "undefined".to_string(), |pid| pid.to_string())
            ));
            Ok(child)
        }
        Err(err) => {
            log.warn(format!("spawned process error: {}", err.message));
            Err(err)
        }
    }
}

/// CreateProcess fails with ERROR_ELEVATION_REQUIRED for an exe whose manifest says requireAdministrator (or with
/// the "run as administrator" compatibility flag); it is reported as EACCES. Only a directly spawned exe can need
/// it: the cmd.exe wrapper for .bat/.cmd/.lnk never does, so EACCES there is a genuine error.
fn needs_elevation(err: &SpawnError, command: &SpawnCommand) -> bool {
    // Windows only: elsewhere EACCES means the file is not executable, which no prompt fixes.
    if !cfg!(windows) {
        return false;
    }
    !command.verbatim && err.code == "EACCES"
}

/// Retry through `Start-Process -Verb RunAs` (docs/research/electron-stack.md section 7.2), which shows the UAC
/// prompt; -PassThru gives the new pid for 'spawned' tracking (its ExecutablePath is hidden from a standard user,
/// so pid liveness is the primary signal). A declined prompt surfaces as "The operation was canceled by the user."
///
/// PORT-NOTE: TS took `Pick<SpawnPlan, 'file' | 'args' | 'cwd' | 'hideWindow'>`; the four fields are the
/// parameters here.
pub fn elevated_start_script(
    file: &str,
    args: &[String],
    cwd: Option<&str>,
    hide_window: bool,
) -> String {
    // -ArgumentList joins an array with spaces without quoting, so one pre-quoted command line is passed instead;
    // PowerShell 5.1 rejects an empty -ArgumentList, so it is omitted when there are no arguments.
    let arg_line = args
        .iter()
        .map(|arg| quote_windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let own_dir;
    let working_directory = match cwd {
        Some(cwd) => cwd,
        None => {
            own_dir = dirname(file);
            &own_dir
        }
    };
    let mut script = format!(
        "$p = Start-Process -FilePath {} -WorkingDirectory {}",
        ps_quote(file),
        ps_quote(working_directory)
    );
    if !arg_line.is_empty() {
        script.push_str(&format!(" -ArgumentList {}", ps_quote(&arg_line)));
    }
    if hide_window {
        script.push_str(" -WindowStyle Hidden");
    }
    script.push_str(" -Verb RunAs -PassThru\n$p.Id");
    script
}

/// The pid of the elevated process, or why there is none (the first line PowerShell wrote, `exit <code>`, or the
/// reason PowerShell itself could not run; empty when nothing is known).
async fn start_elevated(
    io: &dyn LaunchIo,
    target: &SpawnTarget,
    hide_window: bool,
) -> Result<u32, String> {
    let script = elevated_start_script(
        &target.file,
        &target.args,
        target.cwd.as_deref(),
        hide_window,
    );
    let result = io
        .run_power_shell(
            &script,
            RunPowerShellOptions {
                timeout_ms: ELEVATED_START_TIMEOUT_MS,
            },
        )
        .await
        .map_err(|err| err.to_string())?;
    let stdout = js_trim(&result.stdout);
    let pid = parse_int(LINE_BREAK.split(stdout).last().unwrap_or_default());
    match pid.and_then(|pid| u32::try_from(pid).ok()) {
        Some(pid) if result.code == 0 && pid > 0 => Ok(pid),
        _ => {
            let stderr = js_trim(&result.stderr);
            let first = LINE_BREAK.split(stderr).next().unwrap_or_default();
            Err(if first.is_empty() {
                format!("exit {}", result.code)
            } else {
                first.to_string()
            })
        }
    }
}

/// Quote one argument the way CommandLineToArgvW expects (the convention Node itself uses for spawn).
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains(|c: char| is_js_space(c) || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            out.push_str(&"\\".repeat(backslashes * 2 + 1));
            out.push('"');
        } else {
            out.push_str(&"\\".repeat(backslashes));
            out.push(ch);
        }
        backslashes = 0;
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}
