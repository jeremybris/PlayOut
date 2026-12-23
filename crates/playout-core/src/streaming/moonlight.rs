//! Moonlight-qt (the stream client) driven through its command line: `pair`, `list`, `stream` and `quit`. The portable
//! build keeps its settings and pairing certificates in an INI next to the exe, but only when `portable.dat` is in the
//! *working folder*, so every run starts in Moonlight's own folder (otherwise pairing would land in the registry and be
//! lost to the next run's portable settings).

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{StreamResolution, StreamingToolStatus, StreamingToolStatusState};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::task::TaskTracker;

use super::tools::{
    ensure_github_tool, find_tool_file, read_installed_tool, GithubToolOptions, GithubToolSpec,
    InstalledTool, OnToolProgress, MOONLIGHT_TOOL,
};
use crate::achievements::gog::js::js_slice_start;
use crate::emulator_setup::download::Fetch;
use crate::i18n::t_main;
use crate::launcher::launcher::SpawnError;
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;
use crate::util::text::{is_js_whitespace, js_trim};

pub const MOONLIGHT_EXE: &str = "Moonlight.exe";
const LIST_TIMEOUT_MS: u64 = 30_000;
const QUIT_TIMEOUT_MS: u64 = 30_000;
/// How long a window gets to close itself before it is killed (Qt saves its settings on the way out).
const CLOSE_TIMEOUT_MS: u64 = 8_000;
/// How much of an output is kept for a listener that comes later.
const KEPT_OUTPUT_BYTES: usize = 64 * 1024;

/// The lines of Moonlight's log that say what went wrong.
static TELLING_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(?:error|fail|warn)").expect("TELLING_LINE is a valid pattern")
});

/// Windows' own tools by full path: a bare name is looked up in the current folder before PATH.
fn system_tool(name: &str) -> PathBuf {
    let set = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let root = set("SystemRoot")
        .or_else(|| set("windir"))
        .unwrap_or_else(|| "C:\\Windows".into());
    Path::new(&root).join("System32").join(name)
}

// ---------------------------------------------------------------------------------------------------------------------
// The process

/// Gets what a process writes, as it comes; an empty slice says that it closed this output.
pub type OutputListener = Box<dyn FnMut(&[u8]) + Send>;

#[derive(Default)]
struct OutputState {
    /// What was written so far, its last KEPT_OUTPUT_BYTES.
    kept: Vec<u8>,
    ended: bool,
    listeners: Vec<OutputListener>,
}

/// One output of a process (Node's `child.stdout`).
#[derive(Clone, Default)]
struct Output(Arc<Mutex<OutputState>>);

impl Output {
    fn push(&self, chunk: &[u8]) {
        let mut state = self.0.lock();
        let state = &mut *state;
        state.kept.extend_from_slice(chunk);
        let over = state.kept.len().saturating_sub(KEPT_OUTPUT_BYTES);
        state.kept.drain(..over);
        for listener in &mut state.listeners {
            listener(chunk);
        }
    }

    fn end(&self) {
        let mut state = self.0.lock();
        state.ended = true;
        for listener in &mut state.listeners {
            listener(&[]);
        }
    }

    fn listen(&self, mut listener: OutputListener) {
        let mut state = self.0.lock();
        if !state.kept.is_empty() {
            listener(&state.kept);
        }
        if state.ended {
            listener(&[]);
        }
        state.listeners.push(listener);
    }
}

/// A Moonlight process: the launcher's [`ChildProcess`] (reachable through this one) and what it writes.
///
/// PORT-NOTE: Node's `child.stdout` / `child.stderr` are read here by a task each. A listener added later gets what
/// came before it first, so nothing is lost between the start and the listener (Node's stream waited for the first one).
#[derive(Clone)]
pub struct MoonlightChild {
    process: ChildProcess,
    stdout: Output,
    stderr: Output,
    /// The tasks reading the outputs: Node's `'close'` comes after the exit and the end of both.
    readers: TaskTracker,
    /// Ends the process in a way of its own (tests).
    on_kill: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Deref for MoonlightChild {
    type Target = ChildProcess;

    fn deref(&self) -> &ChildProcess {
        &self.process
    }
}

impl MoonlightChild {
    /// A process without outputs to read.
    pub fn new(process: ChildProcess) -> Self {
        let readers = TaskTracker::new();
        readers.close();
        MoonlightChild {
            process,
            stdout: Output::default(),
            stderr: Output::default(),
            readers,
            on_kill: None,
        }
    }

    /// Follow a spawned process, reading the outputs it was given pipes for. Must be called inside a tokio runtime.
    pub fn from_tokio(mut child: tokio::process::Child) -> Self {
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let this = MoonlightChild::new(ChildProcess::from_tokio(child));
        if let Some(stdout) = stdout {
            this.read_stdout(stdout);
        }
        if let Some(stderr) = stderr {
            this.read_stderr(stderr);
        }
        this
    }

    /// What [`MoonlightChild::kill`] does instead of ending a real process (tests).
    pub fn with_kill(mut self, kill: impl Fn() + Send + Sync + 'static) -> Self {
        self.on_kill = Some(Arc::new(kill));
        self
    }

    /// Take `from` as the process's standard output.
    pub fn read_stdout(&self, from: impl AsyncRead + Send + Unpin + 'static) {
        self.read(self.stdout.clone(), from);
    }

    /// Take `from` as the process's error output.
    pub fn read_stderr(&self, from: impl AsyncRead + Send + Unpin + 'static) {
        self.read(self.stderr.clone(), from);
    }

    fn read(&self, output: Output, mut from: impl AsyncRead + Send + Unpin + 'static) {
        self.readers.spawn(async move {
            let mut buf = vec![0u8; 8 * 1024];
            while let Ok(n @ 1..) = from.read(&mut buf).await {
                output.push(&buf[..n]);
            }
            output.end();
        });
    }

    /// `child.stdout.on('data', listener)`. The listener must not call back into this child's outputs.
    pub fn on_stdout(&self, listener: impl FnMut(&[u8]) + Send + 'static) {
        self.stdout.listen(Box::new(listener));
    }

    /// `child.stderr.on('data', listener)`. The listener must not call back into this child's outputs.
    pub fn on_stderr(&self, listener: impl FnMut(&[u8]) + Send + 'static) {
        self.stderr.listen(Box::new(listener));
    }

    /// Resolves with the exit code once the process ended and its outputs were read to their end (Node's `'close'`).
    pub async fn closed(&self) -> Option<i32> {
        let exit = self.process.exited().await;
        self.readers.wait().await;
        exit.code
    }

    /// End the process; false when it already ended.
    pub fn kill(&self) -> bool {
        let running = self.process.kill();
        if let Some(on_kill) = self.on_kill.as_ref().filter(|_| running) {
            on_kill();
        }
        running
    }
}

/// Calls `on_line` with each line of an output, the last one also when nothing ends it (Node's `readline`).
fn by_line(mut on_line: impl FnMut(&str) + Send + 'static) -> impl FnMut(&[u8]) + Send + 'static {
    let mut pending: Vec<u8> = Vec::new();
    move |chunk| {
        if chunk.is_empty() {
            let last = std::mem::take(&mut pending);
            if !last.is_empty() {
                on_line(&String::from_utf8_lossy(&last));
            }
            return;
        }
        for &byte in chunk {
            // A line break of two bytes makes an empty line, which says nothing.
            if byte != b'\n' && byte != b'\r' {
                pending.push(byte);
            } else if !pending.is_empty() {
                on_line(&String::from_utf8_lossy(&pending));
                pending.clear();
            }
        }
    }
}

/// Where a process's outputs go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MoonlightStdio {
    /// Nowhere.
    #[default]
    Ignore,
    /// To PlayOut (there is no input).
    Pipe,
}

/// Node's `SpawnOptions`, the parts Moonlight needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoonlightSpawnOptions {
    pub cwd: Option<PathBuf>,
    pub windows_hide: bool,
    pub stdio: MoonlightStdio,
}

/// PORT-NOTE: answers at once with the child or the error (Node reported both later, through the child's `'spawn'` and
/// `'error'` events).
pub type SpawnFn = Arc<
    dyn Fn(&Path, &[String], &MoonlightSpawnOptions) -> Result<MoonlightChild, SpawnError>
        + Send
        + Sync,
>;

fn default_spawn(
    file: &Path,
    args: &[String],
    options: &MoonlightSpawnOptions,
) -> Result<MoonlightChild, SpawnError> {
    let mut command = tokio::process::Command::new(file);
    command.args(args).stdin(Stdio::null());
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    match options.stdio {
        MoonlightStdio::Ignore => command.stdout(Stdio::null()).stderr(Stdio::null()),
        MoonlightStdio::Pipe => command.stdout(Stdio::piped()).stderr(Stdio::piped()),
    };
    #[cfg(windows)]
    if options.windows_hide {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map(|child| {
            crate::util::child_job::end_with_playout(&child);
            MoonlightChild::from_tokio(child)
        })
        .map_err(|err| SpawnError::from_io(&file.to_string_lossy(), &err))
}

// ---------------------------------------------------------------------------------------------------------------------
// Moonlight

#[derive(Clone)]
pub struct MoonlightDeps {
    /// userData/streaming/moonlight (the release goes in `app/`).
    pub root: PathBuf,
    pub log: Logger,
    pub spawn: Option<SpawnFn>,
    pub fetch: Option<Fetch>,
    /// The release to use (tests).
    pub tool: Option<GithubToolSpec>,
    pub on_status: Option<Arc<dyn Fn(StreamingToolStatus) + Send + Sync>>,
}

/// `MoonlightStreamOptions.displayMode`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MoonlightDisplayMode {
    #[default]
    #[serde(rename = "fullscreen")]
    Fullscreen,
    #[serde(rename = "windowed")]
    Windowed,
    #[serde(rename = "borderless")]
    Borderless,
}

impl MoonlightDisplayMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            MoonlightDisplayMode::Fullscreen => "fullscreen",
            MoonlightDisplayMode::Windowed => "windowed",
            MoonlightDisplayMode::Borderless => "borderless",
        }
    }
}

impl FromStr for MoonlightDisplayMode {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "fullscreen" => Ok(MoonlightDisplayMode::Fullscreen),
            "windowed" => Ok(MoonlightDisplayMode::Windowed),
            "borderless" => Ok(MoonlightDisplayMode::Borderless),
            _ => bail!("unknown display mode: {text}"),
        }
    }
}

/// A screen's size in pixels (TS: the inline type of `MoonlightStreamOptions.screen`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MoonlightScreen {
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MoonlightStreamOptions {
    pub resolution: StreamResolution,
    /// This PC's screen, used for 'auto'. Without it Moonlight keeps its own setting.
    pub screen: Option<MoonlightScreen>,
    pub fps: i64,
    /// 0 = Moonlight's default for the resolution and frame rate.
    pub bitrate_kbps: i64,
    pub display_mode: MoonlightDisplayMode,
}

/// A pairing in progress (TS: the inline type `pair` resolves with).
pub struct MoonlightPairing {
    pub child: MoonlightChild,
    /// Resolves when the pair window has closed. Nothing else depends on it being waited for.
    pub done: BoxFuture<'static, ()>,
}

#[async_trait]
pub trait Moonlight: Send + Sync {
    fn status(&self) -> StreamingToolStatus;

    async fn ensure_installed(
        &self,
        on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool>;

    /// Start pairing with the host using our PIN (the host approves it on its side). The pair window waits for a click
    /// when it is done, so the caller kills it once the host reports the result; `done` resolves when it has closed.
    async fn pair(&self, host: &str, pin: &str) -> anyhow::Result<MoonlightPairing>;

    /// Close a Moonlight window the way its close button does (WM_CLOSE through taskkill without /F), so Qt writes its
    /// settings: a pairing only reaches Moonlight's settings file on a clean exit, and a killed pair window forgets it
    /// (seen with Moonlight 6.2 and Sunshine 2026.914). Falls back to killing it after `timeout_ms`.
    async fn close_window(&self, child: &MoonlightChild, timeout_ms: Option<u64>);

    /// `list <host>` succeeds only when this Moonlight is paired with the host (and can reach it).
    async fn is_paired(&self, host: &str) -> anyhow::Result<bool>;

    /// Start the stream window; it exits when the session ends.
    async fn stream(
        &self,
        host: &str,
        app: &str,
        opts: &MoonlightStreamOptions,
    ) -> anyhow::Result<MoonlightChild>;

    /// Ask the host to close the running app (ends the stream).
    async fn quit(&self, host: &str) -> anyhow::Result<()>;
}

/// The `stream` arguments for the settings: resolution, frame rate, bitrate and window mode.
pub fn stream_args(host: &str, app: &str, opts: &MoonlightStreamOptions) -> Vec<String> {
    let mut args = vec!["stream".to_string(), host.to_string(), app.to_string()];
    if opts.resolution != StreamResolution::Auto {
        args.push(format!("--{}", opts.resolution.as_str()));
    } else if let Some(screen) = opts.screen.filter(|s| s.width > 0.0 && s.height > 0.0) {
        let (width, height) = (screen.width.round() as i64, screen.height.round() as i64);
        args.extend(["--resolution".to_string(), format!("{width}x{height}")]);
    }
    if opts.fps > 0 {
        args.extend(["--fps".to_string(), opts.fps.to_string()]);
    }
    if opts.bitrate_kbps > 0 {
        args.extend(["--bitrate".to_string(), opts.bitrate_kbps.to_string()]);
    }
    // --quit-after: the stream ends when the game does, and leaving the stream closes the game on the host.
    args.extend(["--display-mode", opts.display_mode.as_str(), "--quit-after"].map(String::from));
    args
}

/// `ip` or `ip:port`; refuses anything that could be read as an option.
fn check_host(host: &str) -> anyhow::Result<String> {
    let h = js_trim(host);
    if h.is_empty() || h.starts_with('-') || h.contains(is_js_whitespace) {
        bail!("not a host address: {host}");
    }
    Ok(h.to_string())
}

async fn prepare_portable(path: &Path) -> anyhow::Result<()> {
    tokio::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path.with_file_name("portable.dat"))
        .await?;
    Ok(())
}

/// Wait for a process to close; its exit code, or None when it had none or did not close within `timeout_ms` (it is
/// killed then).
async fn wait_close(child: &MoonlightChild, timeout_ms: Option<u64>) -> Option<i32> {
    if let Some(code) = child.exit_code() {
        return Some(code);
    }
    let Some(timeout_ms) = timeout_ms else {
        return child.closed().await;
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child.closed()).await {
        Ok(code) => code,
        Err(_) => {
            child.kill();
            None
        }
    }
}

struct MoonlightState {
    current: StreamingToolStatus,
    exe: Option<PathBuf>,
}

/// What [`create_moonlight`] returns.
struct MoonlightQt {
    deps: MoonlightDeps,
    spawn: SpawnFn,
    tool_root: PathBuf,
    state: Arc<Mutex<MoonlightState>>,
}

fn tool_status(state: StreamingToolStatusState, version: Option<String>) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version,
        percent: None,
        error: None,
    }
}

impl MoonlightQt {
    fn set_status(&self, next: StreamingToolStatus) {
        self.state.lock().current = next.clone();
        if let Some(on_status) = &self.deps.on_status {
            on_status(next);
        }
    }

    async fn require_exe(&self) -> anyhow::Result<PathBuf> {
        if let Some(exe) = self.state.lock().exe.clone() {
            return Ok(exe);
        }
        let not_installed = || anyhow!(t_main("mainStreaming.moonlight.notInstalled", None));
        let installed = read_installed_tool(&self.tool_root)
            .await
            .ok_or_else(not_installed)?;
        let found = find_tool_file(&installed.dir, MOONLIGHT_EXE, None)
            .await
            .ok_or_else(not_installed)?;
        prepare_portable(&found).await?;
        let missing = {
            let mut state = self.state.lock();
            state.exe = Some(found.clone());
            state.current.state == StreamingToolStatusState::Missing
        };
        if missing {
            self.set_status(tool_status(
                StreamingToolStatusState::Installed,
                Some(installed.tag),
            ));
        }
        Ok(found)
    }

    fn run(&self, path: &Path, args: &[String]) -> Result<MoonlightChild, SpawnError> {
        let options = MoonlightSpawnOptions {
            cwd: path.parent().map(Path::to_path_buf),
            windows_hide: false,
            stdio: MoonlightStdio::Pipe,
        };
        let child = (self.spawn)(path, args, &options).inspect_err(|err| {
            self.deps
                .log
                .warn(format!("Moonlight {}: {}", args[0], err.message));
        })?;
        // Moonlight writes its log to stderr when it is redirected: keep the lines that say what went wrong.
        let on_line = |log: Logger| {
            by_line(move |line| {
                let text = js_trim(line);
                if TELLING_LINE.is_match(text) {
                    log.info(format!("Moonlight: {}", js_slice_start(text, 500)));
                }
            })
        };
        child.on_stdout(on_line(self.deps.log.clone()));
        child.on_stderr(on_line(self.deps.log.clone()));
        Ok(child)
    }

    async fn install(&self, on_progress: Option<OnToolProgress>) -> anyhow::Result<InstalledTool> {
        let progress: OnToolProgress = {
            let state = self.state.clone();
            let on_status = self.deps.on_status.clone();
            Arc::new(move |done, total| {
                let status = StreamingToolStatus {
                    percent: (total > 0)
                        .then(|| (done as f64 / total as f64 * 100.0).round().min(100.0)),
                    ..tool_status(StreamingToolStatusState::Downloading, None)
                };
                state.lock().current = status.clone();
                if let Some(on_status) = &on_status {
                    on_status(status);
                }
                if let Some(on_progress) = &on_progress {
                    on_progress(done, total);
                }
            })
        };
        let installed = ensure_github_tool(GithubToolOptions {
            spec: self
                .deps
                .tool
                .clone()
                .unwrap_or_else(|| MOONLIGHT_TOOL.clone()),
            root: self.tool_root.clone(),
            fetch: self.deps.fetch.clone(),
            log: self.deps.log.clone(),
            required_file: Some(MOONLIGHT_EXE.to_string()),
            on_progress: Some(progress),
        })
        .await?;
        let found = find_tool_file(&installed.dir, MOONLIGHT_EXE, None)
            .await
            .ok_or_else(|| anyhow!("the Moonlight release has no {MOONLIGHT_EXE}"))?;
        prepare_portable(&found).await?;
        self.state.lock().exe = Some(found);
        self.set_status(tool_status(
            StreamingToolStatusState::Installed,
            Some(installed.tag.clone()),
        ));
        Ok(installed)
    }
}

#[async_trait]
impl Moonlight for MoonlightQt {
    fn status(&self) -> StreamingToolStatus {
        self.state.lock().current.clone()
    }

    async fn ensure_installed(
        &self,
        on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool> {
        let before = self.status();
        let result = self.install(on_progress).await;
        if let Err(err) = &result {
            self.set_status(StreamingToolStatus {
                error: Some(err.to_string()),
                ..tool_status(StreamingToolStatusState::Error, before.version)
            });
        }
        result
    }

    async fn pair(&self, host: &str, pin: &str) -> anyhow::Result<MoonlightPairing> {
        if pin.len() != 4 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            bail!("the pairing PIN must be 4 digits");
        }
        let exe = self.require_exe().await?;
        let args = ["pair", &check_host(host)?, "--pin", pin].map(String::from);
        let child = self.run(&exe, &args)?;
        let done = {
            let child = child.clone();
            async move {
                wait_close(&child, None).await;
            }
            .boxed()
        };
        Ok(MoonlightPairing { child, done })
    }

    async fn close_window(&self, child: &MoonlightChild, timeout_ms: Option<u64>) {
        if child.exit_code().is_some() {
            return;
        }
        let Some(pid) = child.pid() else {
            return;
        };
        let options = MoonlightSpawnOptions {
            cwd: None,
            windows_hide: true,
            stdio: MoonlightStdio::Ignore,
        };
        let _ = (self.spawn)(
            &system_tool("taskkill.exe"),
            &["/PID".to_string(), pid.to_string()],
            &options,
        );
        // wait_close kills the window itself when the timeout passes.
        wait_close(child, Some(timeout_ms.unwrap_or(CLOSE_TIMEOUT_MS))).await;
    }

    async fn is_paired(&self, host: &str) -> anyhow::Result<bool> {
        let exe = self.require_exe().await?;
        let args = ["list", &check_host(host)?].map(String::from);
        // One that cannot start is logged by run().
        let Ok(child) = self.run(&exe, &args) else {
            return Ok(false);
        };
        Ok(wait_close(&child, Some(LIST_TIMEOUT_MS)).await == Some(0))
    }

    async fn stream(
        &self,
        host: &str,
        app: &str,
        opts: &MoonlightStreamOptions,
    ) -> anyhow::Result<MoonlightChild> {
        let exe = self.require_exe().await?;
        Ok(self.run(&exe, &stream_args(&check_host(host)?, app, opts))?)
    }

    async fn quit(&self, host: &str) -> anyhow::Result<()> {
        let exe = self.require_exe().await?;
        let args = ["quit", &check_host(host)?].map(String::from);
        if let Ok(child) = self.run(&exe, &args) {
            wait_close(&child, Some(QUIT_TIMEOUT_MS)).await;
        }
        Ok(())
    }
}

pub fn create_moonlight(deps: MoonlightDeps) -> Arc<dyn Moonlight> {
    Arc::new(MoonlightQt {
        spawn: deps
            .spawn
            .clone()
            .unwrap_or_else(|| Arc::new(default_spawn)),
        tool_root: deps.root.join("app"),
        state: Arc::new(Mutex::new(MoonlightState {
            current: tool_status(StreamingToolStatusState::Missing, None),
            exe: None,
        })),
        deps,
    })
}
