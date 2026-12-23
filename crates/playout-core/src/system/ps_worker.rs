//! One long-lived PowerShell process that answers scripts (port of `src/main/system/ps-worker.ts`).

use std::collections::VecDeque;
use std::fmt;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::powershell::{run_power_shell, PowerShellOptions};
use crate::logger::Logger;
use crate::util::text::js_trim;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PsRunOptions {
    /// Fail (and restart the worker) when the script has not answered within this time. Default 10 s.
    pub timeout_ms: Option<u64>,
}

/// Runs PowerShell scripts and returns their output converted to JSON.
#[async_trait]
pub trait PsRunner: Send + Sync {
    /// Run a script and return its output as parsed JSON (`Value::Null` when the script output nothing).
    /// Scripts must `Select-Object` the properties they need: whole CIM instances serialise slowly and deeply.
    /// Fails with a [`PsError`] (inside the `anyhow::Error`) when the script throws, times out or PowerShell is
    /// unavailable.
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> anyhow::Result<Value>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PsErrorCode {
    Script,
    Timeout,
    Exited,
    Unavailable,
    Protocol,
    Disposed,
}

impl PsErrorCode {
    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            PsErrorCode::Script => "script",
            PsErrorCode::Timeout => "timeout",
            PsErrorCode::Exited => "exited",
            PsErrorCode::Unavailable => "unavailable",
            PsErrorCode::Protocol => "protocol",
            PsErrorCode::Disposed => "disposed",
        }
    }
}

impl fmt::Display for PsErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a script gave no result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PsError {
    pub code: PsErrorCode,
    pub message: String,
}

impl PsError {
    pub fn new(code: PsErrorCode, message: impl Into<String>) -> Self {
        PsError {
            code,
            message: message.into(),
        }
    }
}

/// Asked each time the process has rested for `idle_ms`.
pub type KeepWarm = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct PsWorkerOptions {
    pub log: Logger,
    /// Script run once each time a powershell.exe process starts (Add-Type definitions, assembly loads).
    pub init: Option<String>,
    /// Executable to spawn; tests use a bogus name to exercise the one-shot fallback.
    pub exe: Option<String>,
    /// End the powershell.exe process after this long with nothing to run (a resting PowerShell host holds 40-90 MB
    /// of system RAM, more with compiled Add-Type code); the next `run` starts a new one (about 1 s, plus the init
    /// script). Not a crash and not `dispose()`: the worker stays usable. Unset = the process is kept until disposed.
    pub idle_ms: Option<u64>,
    /// While this answers true the idle process is kept anyway (native ops during a game: the overlay must be
    /// quick).
    pub keep_warm: Option<KeepWarm>,
}

impl PsWorkerOptions {
    /// The defaults: no init script, powershell.exe, never closed for being idle.
    pub fn new(log: Logger) -> Self {
        PsWorkerOptions {
            log,
            init: None,
            exe: None,
            idle_ms: None,
            keep_warm: None,
        }
    }
}

/// What does the work behind a [`PsWorker`].
///
/// PORT-NOTE: in TypeScript `PsWorker` was an interface that tests implemented with object literals (the pool's).
/// The app holds workers as one concrete type here, so a test makes its fake from this trait: `PsWorker::new(..)`.
#[async_trait]
pub trait PsWorkerBackend: Send + Sync {
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> Result<Value, PsError>;
    fn is_running(&self) -> bool;
    fn dispose(&self);
}

/// A [`PsRunner`] with a process of its own. Cheap to clone; every clone is the same worker. When the last clone is
/// dropped the process is ended.
#[derive(Clone)]
pub struct PsWorker {
    backend: Arc<dyn PsWorkerBackend>,
}

impl PsWorker {
    pub fn new(backend: Arc<dyn PsWorkerBackend>) -> Self {
        PsWorker { backend }
    }

    /// [`PsRunner::run`] with the error as what it is.
    pub async fn run(&self, script: &str, options: Option<PsRunOptions>) -> Result<Value, PsError> {
        self.backend.run(script, options).await
    }

    /// True while a powershell.exe process is attached and healthy.
    pub fn is_running(&self) -> bool {
        self.backend.is_running()
    }

    /// Ends the process; every later `run` fails with code 'disposed'.
    pub fn dispose(&self) {
        self.backend.dispose();
    }
}

#[async_trait]
impl PsRunner for PsWorker {
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        Ok(self.backend.run(script, options).await?)
    }
}

const MARK: &str = ">>PLAYOUT-PS>>";
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const INIT_TIMEOUT_MS: u64 = 30_000;
const CRASH_WINDOW_MS: u64 = 60_000;
const CRASH_LIMIT: usize = 3;
const COOLDOWN_MS: u64 = 60_000;
const EXIT_GRACE_MS: u64 = 2_000;
/// `windowsHide: true`.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `& $__sb` runs scripts in a child scope, so preferences must be global to reach them.
const PREAMBLE: &str = "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
     $global:ProgressPreference = 'SilentlyContinue'; \
     $global:ErrorActionPreference = 'Stop'";

/// One command line: the script travels base64-encoded (no quoting or line-break issues on stdin) and answers
/// with exactly one line `MARK{"id":n,"ok":bool,"result":...|"error":"..."}` so replies can be matched to jobs.
fn envelope(id: u64, script: &str) -> String {
    let encoded = BASE64.encode(script);
    format!(
        "$__sb = [scriptblock]::Create([System.Text.Encoding]::UTF8.GetString([System.Convert]::FromBase64String('{encoded}'))); \
         try {{ $__r = & $__sb; $__o = @{{ id = {id}; ok = $true; result = $__r }} }} \
         catch {{ $__o = @{{ id = {id}; ok = $false; error = $_.Exception.Message }} }}; \
         [Console]::Out.WriteLine('{MARK}' + (ConvertTo-Json -InputObject $__o -Depth 8 -Compress)); [Console]::Out.Flush()"
    )
}

/// The answer to one command: `{ id?, ok?, result?, error? }`.
struct Reply(Value);

impl Reply {
    fn parse(text: &str) -> Option<Reply> {
        let value: Value = serde_json::from_str(text).ok()?;
        (value.is_object() || value.is_array()).then_some(Reply(value))
    }

    fn is_for(&self, id: u64) -> bool {
        self.0.get("id").and_then(Value::as_u64) == Some(id)
    }

    /// The id as the log shows it.
    fn id_text(&self) -> String {
        self.0
            .get("id")
            .map_or_else(|| "undefined".to_string(), Value::to_string)
    }

    fn into_result(mut self) -> Result<Value, PsError> {
        if self.0.get("ok") == Some(&Value::Bool(true)) {
            return Ok(self
                .0
                .get_mut("result")
                .map(Value::take)
                .unwrap_or(Value::Null));
        }
        let message = match self.0.get("error") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(other) => other.to_string(),
        };
        Err(PsError::new(
            PsErrorCode::Script,
            if message.is_empty() {
                "PowerShell script failed".to_string()
            } else {
                message
            },
        ))
    }
}

/// JS `text.slice(0, max)`: UTF-16 units.
fn head(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

/// The worker of a system without PowerShell (Linux): nothing runs, every script fails with 'unavailable'.
struct UnavailablePsWorker;

#[async_trait]
impl PsWorkerBackend for UnavailablePsWorker {
    async fn run(&self, _script: &str, _options: Option<PsRunOptions>) -> Result<Value, PsError> {
        Err(PsError::new(
            PsErrorCode::Unavailable,
            "PowerShell is not available on this system",
        ))
    }

    fn is_running(&self) -> bool {
        false
    }

    fn dispose(&self) {}
}

/// The worker of a system without PowerShell (Linux): nothing runs, every script fails with 'unavailable'.
pub fn unavailable_ps_worker() -> PsWorker {
    PsWorker::new(Arc::new(UnavailablePsWorker))
}

/// One long-lived `powershell.exe -Command -` process: scripts are written to its stdin one at a time and answered
/// with delimited JSON lines. A fresh process costs ~1 s per call on this machine; the warm worker answers most
/// probes in 10-100 ms. The process is restarted when it exits or a command times out; after three restarts within
/// a minute, commands run in one-shot processes (`run_power_shell`) for a minute before the worker is tried again.
/// With `idle_ms` the process is also ended after that long with nothing queued or running (no crash: the next
/// command just starts a new one).
///
/// Nothing is started until the first `run`, so a worker can be made outside a Tokio runtime.
pub fn create_ps_worker(options: PsWorkerOptions) -> PsWorker {
    let exe = options.exe.filter(|exe| !exe.is_empty());
    // Off Windows there is no PowerShell: every script fails at once as 'unavailable' (callers already treat that as
    // "no answer") and nothing is spawned. A caller that names an executable (tests) still gets the real worker.
    if !cfg!(windows) && exe.is_none() {
        return unavailable_ps_worker();
    }
    PsWorker::new(Arc::new(ProcessWorker {
        shared: Arc::new(Shared {
            log: options.log,
            exe: exe.unwrap_or_else(|| "powershell.exe".to_string()),
            init: options.init.unwrap_or_default(),
            idle_ms: options.idle_ms.filter(|ms| *ms > 0),
            keep_warm: options.keep_warm,
            state: Mutex::new(State::default()),
        }),
    }))
}

/// Who waits for a job.
enum Waiter {
    /// The init script: its outcome is only logged.
    Internal,
    Caller(oneshot::Sender<Result<Value, PsError>>),
}

struct Job {
    id: u64,
    script: String,
    timeout_ms: u64,
    waiter: Waiter,
}

/// The attached process. A session that is no longer `State::session` has ended: whatever its tasks still report is
/// recognised by the id and ignored.
struct Session {
    id: u64,
    /// Lines for its stdin, which closes when this is dropped.
    stdin: mpsc::UnboundedSender<String>,
    /// End the process now.
    kill: CancellationToken,
    /// End the process if it is still there after the grace period.
    close: CancellationToken,
}

struct InFlight {
    job: Job,
    session: u64,
    timer: AbortHandle,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Job>,
    crashes: VecDeque<Instant>,
    session: Option<Session>,
    in_flight: Option<InFlight>,
    idle_timer: Option<AbortHandle>,
    seq: u64,
    sessions: u64,
    disposed: bool,
    cooldown_until: Option<Instant>,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    fn is_session(&self, id: u64) -> bool {
        self.session.as_ref().is_some_and(|s| s.id == id)
    }

    fn clear_idle(&mut self) {
        if let Some(timer) = self.idle_timer.take() {
            timer.abort();
        }
    }

    /// The command running in session `id`, taken out with its timeout stopped.
    fn take_in_flight(&mut self, session: u64) -> Option<Job> {
        if self.in_flight.as_ref()?.session != session {
            return None;
        }
        let in_flight = self.in_flight.take()?;
        in_flight.timer.abort();
        Some(in_flight.job)
    }

    /// Close the session the friendly way (`exit` on stdin, killed after a grace period); never counted as a crash.
    fn close_session(&mut self) {
        if let Some(session) = self.session.take() {
            // A failed send: the process is gone already.
            let _ = session.stdin.send("exit\n".to_string());
            session.close.cancel();
        }
    }
}

struct Shared {
    log: Logger,
    exe: String,
    init: String,
    idle_ms: Option<u64>,
    keep_warm: Option<KeepWarm>,
    state: Mutex<State>,
}

struct ProcessWorker {
    shared: Arc<Shared>,
}

#[async_trait]
impl PsWorkerBackend for ProcessWorker {
    async fn run(&self, script: &str, options: Option<PsRunOptions>) -> Result<Value, PsError> {
        let disposed = || PsError::new(PsErrorCode::Disposed, "PowerShell worker disposed");
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.shared.state.lock();
            if state.disposed {
                return Err(disposed());
            }
            let id = state.next_id();
            state.queue.push_back(Job {
                id,
                script: script.to_string(),
                timeout_ms: options
                    .and_then(|o| o.timeout_ms)
                    .unwrap_or(DEFAULT_TIMEOUT_MS),
                waiter: Waiter::Caller(tx),
            });
            self.shared.pump(&mut state);
        }
        // Every job is settled before it is dropped, so the other error cannot be seen; it would mean the same.
        rx.await.unwrap_or_else(|_| Err(disposed()))
    }

    fn is_running(&self) -> bool {
        self.shared.state.lock().session.is_some()
    }

    fn dispose(&self) {
        let mut state = self.shared.state.lock();
        if state.disposed {
            return;
        }
        state.disposed = true;
        state.clear_idle();
        let error = || PsError::new(PsErrorCode::Disposed, "PowerShell worker disposed");
        if let Some(in_flight) = state.in_flight.take() {
            in_flight.timer.abort();
            self.shared.settle(in_flight.job, Err(error()));
        }
        for job in std::mem::take(&mut state.queue) {
            self.shared.settle(job, Err(error()));
        }
        state.close_session();
    }
}

impl Drop for ProcessWorker {
    fn drop(&mut self) {
        // PORT-NOTE: added. Nothing can use the worker any more, so its process would only linger.
        self.dispose();
    }
}

impl Shared {
    fn settle(&self, job: Job, result: Result<Value, PsError>) {
        match job.waiter {
            // A caller that no longer waits is nobody's problem.
            Waiter::Caller(tx) => {
                let _ = tx.send(result);
            }
            Waiter::Internal => match result {
                Ok(_) => self.log.debug("powershell worker ready"),
                Err(error) => {
                    if error.code == PsErrorCode::Script {
                        self.log.warn(format!(
                            "powershell worker init script failed: {}",
                            error.message
                        ));
                    }
                }
            },
        }
    }

    /// (Re)start the idle countdown: only with a session, an empty queue and nothing in flight (the init job counts
    /// as in flight), all checked again when it fires. Closing takes the session away first, so its exit is no crash.
    fn arm_idle(self: &Arc<Self>, state: &mut State) {
        state.clear_idle();
        let Some(idle_ms) = self.idle_ms else { return };
        if state.disposed || state.in_flight.is_some() || !state.queue.is_empty() {
            return;
        }
        let Some(session) = state.session.as_ref().map(|s| s.id) else {
            return;
        };
        let weak = Arc::downgrade(self);
        state.idle_timer = Some(
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(idle_ms)).await;
                if let Some(shared) = weak.upgrade() {
                    shared.on_idle(session, idle_ms);
                }
            })
            .abort_handle(),
        );
    }

    fn on_idle(self: &Arc<Self>, session: u64, idle_ms: u64) {
        let rests = |state: &State| {
            !state.disposed
                && state.is_session(session)
                && state.in_flight.is_none()
                && state.queue.is_empty()
        };
        {
            let mut state = self.state.lock();
            if !rests(&state) {
                return;
            }
            state.idle_timer = None;
        }
        // Asked outside the lock (it is the caller's code). A failing check means "not needed".
        let warm = self
            .keep_warm
            .as_ref()
            .is_some_and(|keep| crate::main_process::catch_panic(|| keep()).unwrap_or(false));
        let mut state = self.state.lock();
        // A command may have come (and gone, starting a countdown of its own) meanwhile.
        if !rests(&state) || state.idle_timer.is_some() {
            return;
        }
        if warm {
            self.arm_idle(&mut state);
            return;
        }
        self.log.debug(format!(
            "powershell worker idle for {} s; closing it until the next command",
            seconds(idle_ms)
        ));
        state.close_session();
    }

    fn record_crash(&self, state: &mut State) {
        let now = Instant::now();
        state.crashes.push_back(now);
        while state
            .crashes
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_millis(CRASH_WINDOW_MS))
        {
            state.crashes.pop_front();
        }
        if state.crashes.len() >= CRASH_LIMIT {
            state.crashes.clear();
            state.cooldown_until = Some(now + Duration::from_millis(COOLDOWN_MS));
            self.log.warn(format!(
                "powershell worker restarted {CRASH_LIMIT} times within a minute; using one-shot processes for {} s",
                seconds(COOLDOWN_MS)
            ));
        }
    }

    fn end_session(self: &Arc<Self>, state: &mut State, id: u64, reason: &str) {
        if !state.is_session(id) {
            return;
        }
        state.session = None;
        if let Some(job) = state.take_in_flight(id) {
            self.settle(
                job,
                Err(PsError::new(
                    PsErrorCode::Exited,
                    format!("PowerShell worker {reason} before answering"),
                )),
            );
        }
        if !state.disposed {
            self.log
                .debug(format!("powershell worker session ended ({reason})"));
            self.record_crash(state);
            self.pump(state);
        }
    }

    fn kill_session(self: &Arc<Self>, state: &mut State, id: u64, reason: &str) {
        if let Some(session) = state.session.as_ref().filter(|s| s.id == id) {
            session.kill.cancel();
        }
        self.end_session(state, id, reason);
    }

    fn protocol_failure(self: &Arc<Self>, state: &mut State, session: u64, message: String) {
        self.log.warn(format!(
            "powershell worker protocol error: {message}; restarting the worker"
        ));
        if let Some(job) = state.take_in_flight(session) {
            self.settle(job, Err(PsError::new(PsErrorCode::Protocol, message)));
        }
        self.kill_session(state, session, "was restarted after a protocol error");
    }

    fn handle_reply(self: &Arc<Self>, state: &mut State, session: u64, text: &str) {
        let Some(reply) = Reply::parse(text) else {
            self.protocol_failure(
                state,
                session,
                format!("unparseable reply: {}", head(text, 200)),
            );
            return;
        };
        let expected = state
            .in_flight
            .as_ref()
            .filter(|in_flight| in_flight.session == session)
            .map(|in_flight| in_flight.job.id);
        let Some(expected) = expected else {
            self.log.warn(format!(
                "powershell worker: reply #{} arrived without a pending command",
                reply.id_text()
            ));
            return;
        };
        if !reply.is_for(expected) {
            self.protocol_failure(
                state,
                session,
                format!(
                    "reply #{} does not match command #{expected}",
                    reply.id_text()
                ),
            );
            return;
        }
        if let Some(job) = state.take_in_flight(session) {
            self.settle(job, reply.into_result());
        }
        self.pump(state);
    }

    fn on_stdout_line(self: &Arc<Self>, session: u64, line: &str) {
        let mut state = self.state.lock();
        if !state.is_session(session) {
            return;
        }
        if let Some(reply) = line.strip_prefix(MARK) {
            self.handle_reply(&mut state, session, reply);
        } else if !js_trim(line).is_empty() {
            self.log
                .debug(format!("powershell worker output: {}", head(line, 300)));
        }
    }

    fn init_job(&self, state: &mut State) -> Job {
        Job {
            id: state.next_id(),
            script: format!("{PREAMBLE}\n{}", self.init),
            timeout_ms: INIT_TIMEOUT_MS,
            waiter: Waiter::Internal,
        }
    }

    /// Start a process and put its init job first in the queue; `false` when it could not be started.
    ///
    /// PORT-NOTE: Node reported an executable that does not exist through an 'error' event a moment later; here
    /// starting it fails at once. Both count as one crash.
    fn start_session(self: &Arc<Self>, state: &mut State) -> bool {
        let mut command = Command::new(&self.exe);
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-NoLogo",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                self.log
                    .error(format!("powershell worker could not be spawned: {err}"));
                self.record_crash(state);
                return false;
            }
        };
        crate::util::child_job::end_with_playout(&child);
        state.sessions += 1;
        let id = state.sessions;
        let (stdin, lines) = mpsc::unbounded_channel();
        let session = Session {
            id,
            stdin,
            kill: CancellationToken::new(),
            close: CancellationToken::new(),
        };
        if let Some(pipe) = child.stdin.take() {
            tokio::spawn(write_stdin(pipe, lines, self.log.clone()));
        }
        if let Some(pipe) = child.stdout.take() {
            tokio::spawn(read_stdout(pipe, id, Arc::downgrade(self)));
        }
        if let Some(pipe) = child.stderr.take() {
            tokio::spawn(read_stderr(pipe, self.log.clone()));
        }
        tokio::spawn(supervise(
            child,
            id,
            session.kill.clone(),
            session.close.clone(),
            Arc::downgrade(self),
            self.log.clone(),
        ));
        state.session = Some(session);
        // The init job jumps the queue so every later command sees the compiled types and global preferences.
        let init = self.init_job(state);
        state.queue.push_front(init);
        true
    }

    fn send(self: &Arc<Self>, state: &mut State, job: Job) {
        state.clear_idle();
        let Some(session) = state.session.as_ref() else {
            // pump() only sends with a session.
            state.queue.push_front(job);
            return;
        };
        // A failed send: the process is ending, and its end settles the job.
        let _ = session
            .stdin
            .send(format!("{}\n", envelope(job.id, &job.script)));
        let session = session.id;
        let (id, timeout_ms) = (job.id, job.timeout_ms);
        let weak = Arc::downgrade(self);
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            if let Some(shared) = weak.upgrade() {
                shared.on_timeout(session, id);
            }
        })
        .abort_handle();
        state.in_flight = Some(InFlight {
            job,
            session,
            timer,
        });
    }

    fn on_timeout(self: &Arc<Self>, session: u64, job_id: u64) {
        let mut state = self.state.lock();
        if !state
            .in_flight
            .as_ref()
            .is_some_and(|in_flight| in_flight.job.id == job_id)
        {
            return;
        }
        let Some(job) = state.take_in_flight(session) else {
            return;
        };
        let timeout_ms = job.timeout_ms;
        self.settle(
            job,
            Err(PsError::new(
                PsErrorCode::Timeout,
                format!("PowerShell script timed out after {timeout_ms} ms"),
            )),
        );
        self.log.warn(format!(
            "powershell worker command #{job_id} timed out after {timeout_ms} ms; restarting the worker"
        ));
        self.kill_session(&mut state, session, "was restarted after a timeout");
    }

    /// Run a job in a PowerShell process of its own.
    async fn run_fresh(self: Arc<Self>, job: Job) {
        let script = format!(
            "{PREAMBLE}\n{}\n{}",
            self.init,
            envelope(job.id, &job.script)
        );
        let result = run_power_shell(
            &script,
            Some(PowerShellOptions {
                timeout_ms: Some(job.timeout_ms + 5_000),
            }),
        )
        .await;
        let reply = result
            .stdout
            .split('\n')
            .find_map(|line| line.strip_suffix('\r').unwrap_or(line).strip_prefix(MARK))
            .and_then(Reply::parse);
        let outcome = match reply {
            Some(reply) => reply.into_result(),
            None => {
                let detail = js_trim(&result.stderr)
                    .split('\n')
                    .next()
                    .map(|line| line.strip_suffix('\r').unwrap_or(line))
                    .filter(|line| !line.is_empty())
                    .map(|line| format!(": {line}"))
                    .unwrap_or_default();
                Err(PsError::new(
                    PsErrorCode::Unavailable,
                    format!(
                        "PowerShell produced no result (exit code {}){detail}",
                        result.code
                    ),
                ))
            }
        };
        self.settle(job, outcome);
    }

    /// Give the process its next command, starting one when there is none. Called with the state locked, from a
    /// Tokio task.
    fn pump(self: &Arc<Self>, state: &mut State) {
        loop {
            if state.disposed {
                return;
            }
            if state
                .cooldown_until
                .is_some_and(|until| Instant::now() < until)
            {
                for job in std::mem::take(&mut state.queue) {
                    if matches!(job.waiter, Waiter::Internal) {
                        self.settle(job, Ok(Value::Null));
                    } else {
                        tokio::spawn(self.clone().run_fresh(job));
                    }
                }
                return;
            }
            if state.in_flight.is_some() {
                return;
            }
            if state.queue.is_empty() {
                self.arm_idle(state);
                return;
            }
            if state.session.is_none() && !self.start_session(state) {
                // Tried again until the crash limit turns to one-shot processes.
                continue;
            }
            if let Some(job) = state.queue.pop_front() {
                self.send(state, job);
            }
            return;
        }
    }
}

/// Writes the command lines; closes stdin (which ends PowerShell too) when the session is dropped.
async fn write_stdin(
    mut stdin: ChildStdin,
    mut lines: mpsc::UnboundedReceiver<String>,
    log: Logger,
) {
    while let Some(line) = lines.recv().await {
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        }
        .await;
        if let Err(err) = written {
            log.debug(format!("powershell worker stdin error: {err}"));
            return;
        }
    }
}

async fn read_stdout(stdout: impl AsyncRead + Unpin, session: u64, shared: Weak<Shared>) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(read) if read > 0 => {}
            _ => return,
        }
        // Only whole lines count: a half line is the end of a process that died.
        let Some(text) = line.strip_suffix(b"\n") else {
            return;
        };
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        // Read on when the worker is gone: a full pipe would keep the process from ending.
        if let Some(shared) = shared.upgrade() {
            shared.on_stdout_line(session, &String::from_utf8_lossy(text));
        }
    }
}

async fn read_stderr(mut stderr: impl AsyncRead + Unpin, log: Logger) {
    let mut chunk = vec![0u8; 8192];
    // The start of a character cut off at a chunk's end.
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let read = match stderr.read(&mut chunk).await {
            Ok(read) if read > 0 => read,
            _ => return,
        };
        pending.extend_from_slice(&chunk[..read]);
        let whole = match std::str::from_utf8(&pending) {
            Err(err) if err.error_len().is_none() => err.valid_up_to(),
            _ => pending.len(),
        };
        let bytes: Vec<u8> = pending.drain(..whole).collect();
        let decoded = String::from_utf8_lossy(&bytes);
        let text = js_trim(&decoded);
        if !text.is_empty() {
            log.debug(format!("powershell worker stderr: {}", head(text, 500)));
        }
    }
}

/// How a process ended: its exit code, or the signal that ended it.
fn exit_text(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        // Windows' codes are unsigned, as Node showed them (a crash is 3221225477, not -1073741819).
        return if cfg!(windows) {
            (code as u32).to_string()
        } else {
            code.to_string()
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("signal {signal}");
        }
    }
    status.to_string()
}

/// Owns the process: ends it when asked, and reports its end.
async fn supervise(
    mut child: Child,
    session: u64,
    kill: CancellationToken,
    close: CancellationToken,
    shared: Weak<Shared>,
    log: Logger,
) {
    async fn end(child: &mut Child, log: &Logger) -> std::io::Result<ExitStatus> {
        if let Err(err) = child.start_kill() {
            log.debug(format!("powershell worker kill failed: {err}"));
        }
        child.wait().await
    }
    enum Next {
        Ended(std::io::Result<ExitStatus>),
        Kill,
        Close,
    }
    let next = tokio::select! {
        status = child.wait() => Next::Ended(status),
        _ = kill.cancelled() => Next::Kill,
        _ = close.cancelled() => Next::Close,
    };
    let status = match next {
        Next::Ended(status) => status,
        Next::Kill => end(&mut child, &log).await,
        Next::Close => {
            let grace = Duration::from_millis(EXIT_GRACE_MS);
            match tokio::time::timeout(grace, child.wait()).await {
                Ok(status) => status,
                Err(_) => end(&mut child, &log).await,
            }
        }
    };
    let reason = match status {
        Ok(status) => format!("exited ({})", exit_text(&status)),
        Err(err) => {
            log.error(format!("powershell worker failed: {err}"));
            "failed to start".to_string()
        }
    };
    if let Some(shared) = shared.upgrade() {
        let mut state = shared.state.lock();
        shared.end_session(&mut state, session, &reason);
    }
}
