//! The controller reader (docs/home-overlay.md, "Native host"): one long-lived powershell.exe running the C# poller
//! of pad_script.rs. It writes one JSON line per change on stdout; its stdin stays open, and closing it ends the
//! process.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use playout_shared::overlay::PadInfo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;

use super::pad_script::pad_reader_script;
use crate::host::Unsubscribe;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::util::text::js_trim;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReaderState {
    #[serde(rename = "starting")]
    Starting,
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "unavailable")]
    Unavailable,
}

impl ReaderState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReaderState::Starting => "starting",
            ReaderState::Running => "running",
            ReaderState::Unavailable => "unavailable",
        }
    }
}

impl std::fmt::Display for ReaderState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReaderState {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "starting" => Ok(ReaderState::Starting),
            "running" => Ok(ReaderState::Running),
            "unavailable" => Ok(ReaderState::Unavailable),
            other => Err(anyhow!("unknown ReaderState: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReaderStatus {
    pub state: ReaderState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What a reader process tells its parent.
// PORT-NOTE: the TypeScript PadProcess was a Node ChildProcess the reader hung listeners on (`stdout.on('data')`,
// `on('exit')`, …). Here the spawn function is handed one sink, and the process reports through it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadProcessEvent {
    /// `stdout.on('data')`: a piece of output, already text (UTF-8).
    Stdout(String),
    /// `stderr.on('data')`.
    Stderr(String),
    /// `stdin.on('error')`.
    StdinError(String),
    /// `on('error')`: the process could not be started, or was lost.
    Error(String),
    /// `on('exit')`.
    Exit {
        code: Option<i32>,
        signal: Option<String>,
    },
}

/// Where a reader process reports (the listeners of the TypeScript version).
pub type PadEventSink = Arc<dyn Fn(PadProcessEvent) + Send + Sync>;

/// The part of a child process the reader uses (tests pass a fake).
pub trait PadProcess: Send + Sync {
    /// `stdin.write(chunk)`.
    fn write_stdin(&self, chunk: &str);
    /// `stdin.end()`.
    fn end_stdin(&self) -> Result<()>;
    fn kill(&self) -> Result<()>;
}

/// `{ windowsHide, stdio: ['pipe', 'pipe', 'pipe'] }`: the three streams are always pipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadSpawnOptions {
    pub windows_hide: bool,
}

/// `(command, args, options) => PadProcess`, plus the sink the process reports through.
pub type PadSpawn = Arc<
    dyn Fn(&str, &[String], &PadSpawnOptions, PadEventSink) -> Result<Arc<dyn PadProcess>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct PadReaderDeps {
    pub log: Logger,
    /// Where SDL2.dll is (sdl.rs), asked again at every start so a newly installed copy is picked up.
    pub sdl_dir: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    /// Close Xbox Game Bar whenever it starts (Settings › Controls › Turn off Xbox Game Bar); read at every start.
    pub close_game_bar: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub spawn: Option<PadSpawn>,
}

/// One parsed stdout line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum PadLine {
    #[serde(rename = "ready", rename_all = "camelCase")]
    Ready { sdl: bool, sdl_error: String },
    #[serde(rename = "pads")]
    Pads { pads: Vec<PadInfo> },
}

const BUTTON_MASK: u32 = 0x1ffff;

/// `N` finite numbers clamped to min..max, or `None` when the value is not such an array.
fn numbers<const N: usize>(value: Option<&Value>, min: f64, max: f64) -> Option<[f64; N]> {
    let list = value?.as_array()?;
    if list.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (slot, v) in out.iter_mut().zip(list) {
        // `+ 0.0` turns a -0 into 0, so a stick at rest compares equal however it was written.
        *slot = v.as_f64()?.max(min).min(max) + 0.0;
    }
    Some(out)
}

/// `buttons & BUTTON_MASK` for a whole number (JavaScript's ToInt32 first: the low 32 bits).
fn button_bits(value: Option<&Value>) -> u32 {
    let Some(v) = value else {
        return 0;
    };
    if let Some(i) = v.as_i64() {
        return (i as u32) & BUTTON_MASK;
    }
    if let Some(u) = v.as_u64() {
        return (u as u32) & BUTTON_MASK;
    }
    match v.as_f64() {
        Some(f) if f.fract() == 0.0 => (f.rem_euclid(4_294_967_296.0) as u64 as u32) & BUTTON_MASK,
        _ => 0,
    }
}

/// A stdout line of the reader, or `None` for anything else (blank lines, PowerShell noise).
pub fn parse_pad_line(line: &str) -> Option<PadLine> {
    let text = js_trim(line);
    if !text.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    if obj.get("ready") == Some(&Value::Bool(true)) {
        return Some(PadLine::Ready {
            sdl: obj.get("sdl") == Some(&Value::Bool(true)),
            sdl_error: obj
                .get("sdlError")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
    if let Some(list) = obj.get("pads").and_then(Value::as_array) {
        let mut pads: Vec<PadInfo> = Vec::new();
        for p in list {
            if !p.is_object() && !p.is_array() {
                continue;
            }
            let Some(id) = p
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let name = p
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or("Controller");
            pads.push(PadInfo {
                id: id.to_string(),
                name: name.to_string(),
                buttons: button_bits(p.get("buttons")),
                // Sticks and triggers (the in-game overlay's navigation); absent or malformed ones are left out.
                axes: numbers::<4>(p.get("axes"), -1.0, 1.0),
                triggers: numbers::<2>(p.get("triggers"), 0.0, 1.0),
            });
        }
        return Some(PadLine::Pads { pads });
    }
    None
}

/// `text.slice(0, max)`: the first `max` UTF-16 code units.
fn utf16_prefix(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// The one-sentence reason from what PowerShell wrote to stderr: its first non-empty line (an error's later lines
/// are "At line:1 char:1" and the script excerpt), capped so it fits the Controls page.
pub fn stderr_message(stderr: &str) -> Option<String> {
    let line = stderr
        .split('\n')
        .map(|l| js_trim(l.strip_suffix('\r').unwrap_or(l)))
        .find(|l| !l.is_empty())?;
    if line.encode_utf16().count() > 300 {
        Some(format!("{}...", utf16_prefix(line, 297)))
    } else {
        Some(line.to_string())
    }
}

/// Wait before restart number `n` (1-based), in milliseconds: 1 s, 2 s, 4 s … capped at 30 s.
pub fn restart_delay(n: usize) -> u64 {
    let doublings = n.saturating_sub(1).min(16) as u32;
    (1000u64 << doublings).min(30_000)
}

/// The reader is given up on after this many exits within CRASH_WINDOW_MS.
pub const CRASH_LIMIT: usize = 5;
const CRASH_WINDOW_MS: u64 = 60_000;
/// Compiling the C# takes ~1-2 s; a reader that has said nothing after this long is stuck.
const READY_TIMEOUT_MS: u64 = 30_000;
const STOP_GRACE_MS: u64 = 2_000;

// --- the real process ---------------------------------------------------------------------------------------------

/// Bytes to text across chunk borders (`stream.setEncoding('utf8')`): a character cut in two waits for its rest.
#[derive(Default)]
struct Utf8Chunks {
    pending: Vec<u8>,
}

impl Utf8Chunks {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut at = 0;
        loop {
            match std::str::from_utf8(&self.pending[at..]) {
                Ok(text) => {
                    out.push_str(text);
                    at = self.pending.len();
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&self.pending[at..at + valid]));
                    at += valid;
                    match err.error_len() {
                        // Bytes that are no UTF-8 at all.
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            at += bad;
                        }
                        // The start of a character whose rest has not arrived.
                        None => break,
                    }
                }
            }
        }
        self.pending.drain(..at);
        out
    }

    fn finish(&mut self) -> String {
        let rest = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        rest
    }
}

enum StdinMessage {
    Write(String),
    End,
}

struct ChildPadProcess {
    stdin: mpsc::UnboundedSender<StdinMessage>,
    kill: Arc<Notify>,
}

impl PadProcess for ChildPadProcess {
    fn write_stdin(&self, chunk: &str) {
        // A closed channel is a process that is gone; its exit is reported on its own.
        let _ = self.stdin.send(StdinMessage::Write(chunk.to_string()));
    }

    fn end_stdin(&self) -> Result<()> {
        self.stdin
            .send(StdinMessage::End)
            .map_err(|_| anyhow!("the reader's stdin is already closed"))
    }

    fn kill(&self) -> Result<()> {
        self.kill.notify_one();
        Ok(())
    }
}

fn pump<R: AsyncRead + Unpin + Send + 'static>(
    handle: &Handle,
    mut stream: R,
    sink: PadEventSink,
    wrap: fn(String) -> PadProcessEvent,
) {
    handle.spawn(async move {
        let mut decoder = Utf8Chunks::default();
        let mut buffer = vec![0u8; 8192];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = decoder.push(&buffer[..n]);
                    if !text.is_empty() {
                        sink(wrap(text));
                    }
                }
            }
        }
        let rest = decoder.finish();
        if !rest.is_empty() {
            sink(wrap(rest));
        }
    });
}

#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    // PORT-NOTE: Node names the signal ('SIGTERM'); this gives its number.
    status.signal().map(|signal| format!("signal {signal}"))
}

#[cfg(not(unix))]
fn signal_of(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

/// `child_process.spawn` with three pipes, on the async runtime.
fn default_spawn(
    command: &str,
    args: &[String],
    options: &PadSpawnOptions,
    sink: PadEventSink,
) -> Result<Arc<dyn PadProcess>> {
    let handle = Handle::try_current()
        .map_err(|_| anyhow!("spawn {command}: no async runtime to read it on"))?;
    let _runtime = handle.enter();
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    if options.windows_hide {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = options;
    let mut child = cmd
        .spawn()
        .map_err(|err| anyhow!("spawn {command}: {err}"))?;
    crate::util::child_job::end_with_playout(&child);

    if let Some(stdout) = child.stdout.take() {
        pump(&handle, stdout, sink.clone(), PadProcessEvent::Stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        pump(&handle, stderr, sink.clone(), PadProcessEvent::Stderr);
    }

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<StdinMessage>();
    let stdin = child.stdin.take();
    let stdin_sink = sink.clone();
    handle.spawn(async move {
        let Some(mut stdin) = stdin else {
            return;
        };
        while let Some(message) = stdin_rx.recv().await {
            match message {
                StdinMessage::Write(chunk) => {
                    let written = async {
                        stdin.write_all(chunk.as_bytes()).await?;
                        stdin.flush().await
                    }
                    .await;
                    if let Err(err) = written {
                        stdin_sink(PadProcessEvent::StdinError(err.to_string()));
                        break;
                    }
                }
                StdinMessage::End => break,
            }
        }
        // Dropping the pipe closes it: the reader's watch thread sees the end of its stdin and exits.
        let _ = stdin.shutdown().await;
    });

    let kill = Arc::new(Notify::new());
    let killed = kill.clone();
    handle.spawn(async move {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = killed.notified() => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        match status {
            Ok(status) => sink(PadProcessEvent::Exit {
                code: status.code(),
                signal: signal_of(&status),
            }),
            Err(err) => sink(PadProcessEvent::Error(err.to_string())),
        }
    });

    Ok(Arc::new(ChildPadProcess {
        stdin: stdin_tx,
        kill,
    }))
}

// --- timers -------------------------------------------------------------------------------------------------------

enum TimerHandle {
    Task(tokio::task::AbortHandle),
    Thread(Arc<AtomicBool>),
}

impl TimerHandle {
    fn cancel(&self) {
        match self {
            TimerHandle::Task(task) => task.abort(),
            TimerHandle::Thread(cancelled) => cancelled.store(true, Ordering::SeqCst),
        }
    }
}

/// `setTimeout(f, ms)`: on the async runtime when there is one (tests pause its clock), else on a thread.
fn set_timeout(
    runtime: Option<&Handle>,
    ms: u64,
    f: impl FnOnce() + Send + 'static,
) -> TimerHandle {
    match runtime.cloned().or_else(|| Handle::try_current().ok()) {
        Some(handle) => {
            let task = handle.spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                f();
            });
            TimerHandle::Task(task.abort_handle())
        }
        None => {
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = cancelled.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(ms));
                if !flag.load(Ordering::SeqCst) {
                    f();
                }
            });
            TimerHandle::Thread(cancelled)
        }
    }
}

/// A timer the reader may clear: `id` tells a timer that fires whether it is still the one that was set.
struct Timer {
    id: u64,
    handle: TimerHandle,
}

// --- the reader ---------------------------------------------------------------------------------------------------

type PadListener = Arc<dyn Fn(&[PadInfo]) + Send + Sync>;
type StatusListener = Arc<dyn Fn(&ReaderStatus) + Send + Sync>;

struct SessionData {
    buffer: String,
    stderr: String,
    ended: bool,
}

/// One powershell.exe.
struct Session {
    /// The run it was started for (see [`State::epoch`]).
    epoch: u64,
    proc: Mutex<Option<Arc<dyn PadProcess>>>,
    data: Mutex<SessionData>,
}

struct State {
    current: Option<Arc<Session>>,
    wanted: bool,
    /// Counts the start() and stop() calls that took effect: what was begun under an older number has been overtaken.
    // PORT-NOTE: added. TypeScript ran start(), stop(), launch() and the process's events one after another on one
    // thread. Here they can meet, and a stop() during a launch must not leave a powershell.exe nobody owns, nor a
    // start() during one a second reader.
    epoch: u64,
    /// A launch is under way: `current` is not set yet.
    launching: bool,
    restart_timer: Option<Timer>,
    ready_timer: Option<Timer>,
    /// When the reader last ended, oldest first.
    // PORT-NOTE: the runtime's clock (which tests pause) in place of Date.now(): only differences are used.
    crashes: VecDeque<Instant>,
    pad_list: Vec<PadInfo>,
    pad_key: String,
    status: ReaderStatus,
    pad_listeners: Vec<(u64, PadListener)>,
    status_listeners: Vec<(u64, StatusListener)>,
    next_id: u64,
    /// The runtime the reader was started on: where its timers run.
    runtime: Option<Handle>,
}

impl State {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// The run `epoch` was neither stopped nor started over.
    fn is_live(&self, epoch: u64) -> bool {
        self.wanted && self.epoch == epoch
    }

    fn is_current(&self, session: &Arc<Session>) -> bool {
        self.current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, session))
    }

    fn clear_ready_timer(&mut self) {
        if let Some(timer) = self.ready_timer.take() {
            timer.handle.cancel();
        }
    }

    fn clear_timers(&mut self) {
        if let Some(timer) = self.restart_timer.take() {
            timer.handle.cancel();
        }
        self.clear_ready_timer();
    }
}

struct Inner {
    log: Logger,
    sdl_dir: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    close_game_bar: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    spawn: PadSpawn,
    state: Mutex<State>,
}

fn off_status() -> ReaderStatus {
    ReaderStatus {
        state: ReaderState::Unavailable,
        message: Some(t_main("mainApp.padReader.off", None)),
    }
}

impl Inner {
    /// `setStatus`, unless `still` says the caller has been overtaken (see the note on [`State::epoch`]).
    fn set_status(&self, next: ReaderStatus, still: impl FnOnce(&State) -> bool) {
        let listeners: Vec<StatusListener> = {
            let mut state = self.state.lock();
            if !still(&state) || next == state.status {
                return;
            }
            state.status = next.clone();
            state
                .status_listeners
                .iter()
                .map(|(_, l)| l.clone())
                .collect()
        };
        // Outside the lock: a listener may ask the reader for its pads or status.
        for l in listeners {
            l(&next);
        }
    }

    /// `setPads`, unless `still` says the caller has been overtaken.
    fn set_pads(&self, next: Vec<PadInfo>, still: impl FnOnce(&State) -> bool) {
        let key = serde_json::to_string(&next).unwrap_or_default();
        let listeners: Vec<PadListener> = {
            let mut state = self.state.lock();
            if !still(&state) || key == state.pad_key {
                return;
            }
            state.pad_key = key;
            state.pad_list = next.clone();
            state.pad_listeners.iter().map(|(_, l)| l.clone()).collect()
        };
        for l in listeners {
            l(&next);
        }
    }

    // PORT-NOTE: a line only counts while its process is the current one. In TypeScript the lines left in a chunk
    // still counted after a listener had called stop(), and brought a stopped reader's pads back; here stop() can
    // also come in from another thread between two lines.
    fn on_line(&self, session: &Arc<Session>, line: &str) {
        let Some(parsed) = parse_pad_line(line) else {
            if !js_trim(line).is_empty() {
                self.log
                    .debug(format!("pad reader output: {}", utf16_prefix(line, 300)));
            }
            return;
        };
        match parsed {
            PadLine::Ready { sdl, sdl_error } => {
                {
                    let mut state = self.state.lock();
                    if !state.is_current(session) {
                        return;
                    }
                    state.clear_ready_timer();
                }
                if !sdl_error.is_empty() {
                    self.log.warn(format!(
                        "pad reader: SDL2 not loaded ({sdl_error}); XInput pads only"
                    ));
                } else {
                    self.log.info(format!(
                        "pad reader running ({})",
                        if sdl { "XInput + SDL2" } else { "XInput only" }
                    ));
                }
                self.set_status(
                    ReaderStatus {
                        state: ReaderState::Running,
                        message: None,
                    },
                    |state| state.is_current(session),
                );
            }
            PadLine::Pads { pads } => self.set_pads(pads, |state| state.is_current(session)),
        }
    }

    fn on_event(self: &Arc<Self>, session: &Arc<Session>, event: PadProcessEvent) {
        match event {
            PadProcessEvent::Stdout(chunk) => {
                let lines: Vec<String> = {
                    let mut data = session.data.lock();
                    if data.ended {
                        return;
                    }
                    data.buffer.push_str(&chunk);
                    let mut lines = Vec::new();
                    while let Some(nl) = data.buffer.find('\n') {
                        let rest = data.buffer.split_off(nl + 1);
                        let mut line = std::mem::replace(&mut data.buffer, rest);
                        line.pop();
                        if line.ends_with('\r') {
                            line.pop();
                        }
                        lines.push(line);
                    }
                    lines
                };
                for line in lines {
                    self.on_line(session, &line);
                }
            }
            PadProcessEvent::Stderr(chunk) => {
                // Only the start matters (the first error line); the cap keeps a chatty failure from growing it
                // forever.
                let mut data = session.data.lock();
                if data.stderr.encode_utf16().count() < 8192 {
                    data.stderr.push_str(&chunk);
                }
            }
            PadProcessEvent::StdinError(message) => {
                self.log.debug(format!("pad reader stdin error: {message}"));
            }
            PadProcessEvent::Error(message) => self.end(session, &message),
            PadProcessEvent::Exit { code, signal } => {
                // Node reports a Windows exit code as unsigned (3221225794, not -1073741502).
                let what = code
                    .map(|code| (code as u32).to_string())
                    .or(signal)
                    .unwrap_or_else(|| "null".to_string());
                self.end(session, &format!("exited ({what})"));
            }
        }
    }

    /// Start a process for the run `epoch` (see [`State::epoch`]).
    fn launch(self: &Arc<Self>, epoch: u64) {
        {
            let mut state = self.state.lock();
            if !state.is_live(epoch) {
                return;
            }
            state.restart_timer = None;
            state.launching = true;
        }
        self.set_status(
            ReaderStatus {
                state: ReaderState::Starting,
                message: None,
            },
            |state| state.is_live(epoch),
        );
        let sdl_dir = (self.sdl_dir)();
        let close_game_bar = self.close_game_bar.as_ref().is_some_and(|f| f());
        let script = pad_reader_script(sdl_dir.as_deref(), Some(16.0), Some(close_game_bar));
        // A listener (or another thread) may have stopped the reader meanwhile: nothing is started then.
        if !self.state.lock().is_live(epoch) {
            return;
        }

        let session = Arc::new(Session {
            epoch,
            proc: Mutex::new(None),
            data: Mutex::new(SessionData {
                buffer: String::new(),
                stderr: String::new(),
                ended: false,
            }),
        });
        // Weak on both sides: neither a process that lingers nor its pipes keep the reader (or a session it has
        // let go of, whose events no longer count) alive.
        let reader = Arc::downgrade(self);
        let of_session = Arc::downgrade(&session);
        let sink: PadEventSink = Arc::new(move |event| {
            if let (Some(reader), Some(session)) = (reader.upgrade(), of_session.upgrade()) {
                reader.on_event(&session, event);
            }
        });
        let args: Vec<String> = [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "-",
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        let proc = match (self.spawn)(
            "powershell.exe",
            &args,
            &PadSpawnOptions { windows_hide: true },
            sink,
        ) {
            Ok(proc) => proc,
            Err(err) => {
                self.on_ended(epoch, None, &err.to_string());
                return;
            }
        };
        *session.proc.lock() = Some(proc.clone());
        {
            let mut state = self.state.lock();
            // PORT-NOTE: a real process reports from other threads, so it can have ended (and been counted) before
            // spawn returned; Node only ever delivered its events later.
            if session.data.lock().ended {
                return;
            }
            if !state.is_live(epoch) {
                // stop() came in while the process was being started, too early to find it: ended here instead.
                drop(state);
                session.data.lock().ended = true;
                if let Err(err) = proc.end_stdin() {
                    self.log
                        .debug(format!("pad reader stdin close failed: {err}"));
                }
                // Already gone is fine. It was given no script, so there is nothing to wait for.
                let _ = proc.kill();
                return;
            }
            state.launching = false;
            state.current = Some(session.clone());
            // Set before the script is written: the answer comes in on another thread, and "ready" clears this.
            self.set_ready_timer(&mut state, session.clone(), proc.clone());
        }
        // CRLF: what powershell.exe expects on a redirected stdin. The stream stays open; closing it stops the
        // reader.
        proc.write_stdin(&format!(
            "{}\r\n",
            script.split('\n').collect::<Vec<_>>().join("\r\n")
        ));
    }

    fn set_ready_timer(
        self: &Arc<Self>,
        state: &mut State,
        session: Arc<Session>,
        proc: Arc<dyn PadProcess>,
    ) {
        let id = state.id();
        let reader = Arc::downgrade(self);
        let runtime = state.runtime.clone();
        let handle = set_timeout(runtime.as_ref(), READY_TIMEOUT_MS, move || {
            let Some(reader) = reader.upgrade() else {
                return;
            };
            {
                let mut state = reader.state.lock();
                if state.ready_timer.as_ref().map(|t| t.id) != Some(id) {
                    return;
                }
                state.ready_timer = None;
            }
            reader
                .log
                .warn("pad reader did not start within 30 s; restarting it");
            // Already gone is fine.
            let _ = proc.kill();
            reader.end(&session, "did not start in time");
        });
        if let Some(old) = state.ready_timer.replace(Timer { id, handle }) {
            old.handle.cancel();
        }
    }

    fn end(self: &Arc<Self>, session: &Arc<Session>, reason: &str) {
        let stderr = {
            let mut data = session.data.lock();
            if data.ended {
                return;
            }
            data.ended = true;
            data.stderr.clone()
        };
        {
            let mut state = self.state.lock();
            if state.is_current(session) {
                state.current = None;
            }
        }
        self.on_ended(session.epoch, Some(&stderr), reason);
    }

    /// `session_stderr`: what the process that ended wrote to stderr; `None` when none was started.
    fn on_ended(self: &Arc<Self>, epoch: u64, session_stderr: Option<&str>, reason: &str) {
        {
            let mut state = self.state.lock();
            // Stopped (which cleared the timers and the pads itself), or already started over.
            if !state.is_live(epoch) {
                return;
            }
            state.launching = false;
            state.clear_ready_timer();
        }
        self.set_pads(Vec::new(), |state| state.is_live(epoch));
        let message = session_stderr
            .and_then(stderr_message)
            .unwrap_or_else(|| reason.to_string());
        let now = Instant::now();
        let crash_count = {
            let mut state = self.state.lock();
            if !state.is_live(epoch) {
                return;
            }
            state.crashes.push_back(now);
            while state.crashes.front().is_some_and(|first| {
                now.duration_since(*first) > Duration::from_millis(CRASH_WINDOW_MS)
            }) {
                state.crashes.pop_front();
            }
            state.crashes.len()
        };
        self.log.warn(format!(
            "pad reader {reason}{}",
            if session_stderr.is_some_and(|stderr| !stderr.is_empty()) {
                format!(": {message}")
            } else {
                String::new()
            }
        ));
        if crash_count >= CRASH_LIMIT {
            self.log.error(format!(
                "pad reader gave up after {CRASH_LIMIT} exits within a minute: {message}"
            ));
            self.set_status(
                ReaderStatus {
                    state: ReaderState::Unavailable,
                    message: Some(message),
                },
                |state| state.is_live(epoch),
            );
            return;
        }
        self.set_status(
            ReaderStatus {
                state: ReaderState::Starting,
                message: Some(message),
            },
            |state| state.is_live(epoch),
        );
        let mut state = self.state.lock();
        // Stopped or started over meanwhile (a listener, another thread): nothing is restarted then.
        if !state.is_live(epoch) {
            return;
        }
        let id = state.id();
        let reader = Arc::downgrade(self);
        let runtime = state.runtime.clone();
        let handle = set_timeout(runtime.as_ref(), restart_delay(crash_count), move || {
            let Some(reader) = reader.upgrade() else {
                return;
            };
            if reader.state.lock().restart_timer.as_ref().map(|t| t.id) != Some(id) {
                return;
            }
            reader.launch(epoch);
        });
        if let Some(old) = state.restart_timer.replace(Timer { id, handle }) {
            old.handle.cancel();
        }
    }
}

/// The controller reader. Cheap to clone: every clone is the same reader.
#[derive(Clone)]
pub struct PadReader {
    inner: Arc<Inner>,
}

impl PadReader {
    /// Start reading (no-op while running). After 'unavailable', starts over with a fresh crash count.
    // PORT-NOTE: must be called on the async runtime (the process's pipes and the restart timers run on it).
    pub fn start(&self) {
        let epoch = {
            let mut state = self.inner.state.lock();
            if state.wanted
                && (state.current.is_some() || state.restart_timer.is_some() || state.launching)
            {
                return;
            }
            state.wanted = true;
            state.epoch += 1;
            state.launching = true;
            state.crashes.clear();
            if let Ok(handle) = Handle::try_current() {
                state.runtime = Some(handle);
            }
            state.epoch
        };
        self.inner.launch(epoch);
    }

    /// Stop: closes the reader's stdin (it exits on its own), killing it if it lingers. Pads are cleared.
    pub fn stop(&self) {
        let (epoch, session, runtime) = {
            let mut state = self.inner.state.lock();
            state.wanted = false;
            state.epoch += 1;
            state.launching = false;
            state.clear_timers();
            (state.epoch, state.current.take(), state.runtime.clone())
        };
        if let Some(session) = session {
            let was_running = {
                let mut data = session.data.lock();
                !std::mem::replace(&mut data.ended, true)
            };
            let proc = session.proc.lock().clone();
            if let (true, Some(proc)) = (was_running, proc) {
                if let Err(err) = proc.end_stdin() {
                    self.inner
                        .log
                        .debug(format!("pad reader stdin close failed: {err}"));
                }
                set_timeout(runtime.as_ref(), STOP_GRACE_MS, move || {
                    // Already gone is fine.
                    let _ = proc.kill();
                });
            }
        }
        self.inner.set_pads(Vec::new(), |_| true);
        self.inner
            .set_status(off_status(), |state| state.epoch == epoch);
    }

    pub fn pads(&self) -> Vec<PadInfo> {
        self.inner.state.lock().pad_list.clone()
    }

    /// Called with every change of the pads (connection or buttons). Returns an unsubscribe function.
    pub fn on_pads(&self, listener: impl Fn(&[PadInfo]) + Send + Sync + 'static) -> Unsubscribe {
        let id = {
            let mut state = self.inner.state.lock();
            let id = state.id();
            state.pad_listeners.push((id, Arc::new(listener)));
            id
        };
        let inner: Weak<Inner> = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = inner.upgrade() {
                inner.state.lock().pad_listeners.retain(|(i, _)| *i != id);
            }
        })
    }

    pub fn status(&self) -> ReaderStatus {
        self.inner.state.lock().status.clone()
    }

    pub fn on_status(
        &self,
        listener: impl Fn(&ReaderStatus) + Send + Sync + 'static,
    ) -> Unsubscribe {
        let id = {
            let mut state = self.inner.state.lock();
            let id = state.id();
            state.status_listeners.push((id, Arc::new(listener)));
            id
        };
        let inner: Weak<Inner> = Arc::downgrade(&self.inner);
        Box::new(move || {
            if let Some(inner) = inner.upgrade() {
                inner
                    .state
                    .lock()
                    .status_listeners
                    .retain(|(i, _)| *i != id);
            }
        })
    }
}

pub fn create_pad_reader(deps: PadReaderDeps) -> PadReader {
    let PadReaderDeps {
        log,
        sdl_dir,
        close_game_bar,
        spawn,
    } = deps;
    let spawn: PadSpawn = match spawn {
        Some(spawn) => spawn,
        None => Arc::new(default_spawn),
    };
    PadReader {
        inner: Arc::new(Inner {
            log,
            sdl_dir,
            close_game_bar,
            spawn,
            state: Mutex::new(State {
                current: None,
                wanted: false,
                epoch: 0,
                launching: false,
                restart_timer: None,
                ready_timer: None,
                crashes: VecDeque::new(),
                pad_list: Vec::new(),
                pad_key: "[]".to_string(),
                status: off_status(),
                pad_listeners: Vec::new(),
                status_listeners: Vec::new(),
                next_id: 0,
                runtime: Handle::try_current().ok(),
            }),
        }),
    }
}
