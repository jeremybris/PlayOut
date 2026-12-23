// The process list the session tracker polls: CIM through a warm PowerShell worker (tasklist as the fallback for
// names), /proc on Linux, and the predicates the tracker matches a game's processes with.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::linux_processes::create_linux_process_io;
use crate::logger::Logger;
use crate::system::ps_worker::{create_ps_worker, PsRunOptions, PsWorkerOptions};
use crate::util::paths::{is_inside, normalize_path};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProcessInfo {
    pub pid: u32,
    /// `None` when the source does not report it (tasklist).
    pub parent_pid: Option<u32>,
    /// Image name with extension as Windows reports it, e.g. 'Notepad.exe'.
    pub name: String,
    /// Full executable path; `None` for protected processes or when the source does not report it.
    pub path: Option<String>,
    /// Windows session id. Session 0 holds services, which never count as a running game.
    pub session_id: i64,
    /// Process creation time as epoch ms; `None` when the source does not report it (tasklist, a protected
    /// process). Windows reuses pids as soon as a process is gone, so pid + creation time is the process identity.
    #[serde(default)]
    pub created_at: Option<i64>,
}

/// How old a process list launcher.processes() hands out may be (main_process).
pub const PROCESS_LIST_REUSE_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcessListOptions {
    /// Reuse a list that completed less than this many ms ago instead of polling again (default 0).
    pub max_age_ms: Option<u64>,
}

#[async_trait]
pub trait ProcessMonitor: Send + Sync {
    /// Every process with pid, parent pid, name and executable path (CIM through the warm PowerShell worker:
    /// ~1 s for the first call, then well under a second per poll).
    async fn list(&self, options: Option<ProcessListOptions>) -> anyhow::Result<Vec<ProcessInfo>>;
    /// Processes for name matching. Uses the same CIM poll while PowerShell works (the warm worker beats
    /// tasklist's ~450 ms spawn) and falls back to tasklist, which reports no paths, when it does not.
    async fn list_names(
        &self,
        options: Option<ProcessListOptions>,
    ) -> anyhow::Result<Vec<ProcessInfo>>;
    /// Liveness check for a pid without spawning anything (process.kill(pid, 0)).
    fn is_pid_alive(&self, pid: u32) -> bool;
    /// Stop the PowerShell worker and its idle timer; a later list() starts a fresh one.
    fn dispose(&self);
}

/// Raw row of the CIM query as PowerShell serialises it.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RawCimProcess {
    #[serde(rename = "ProcessId")]
    pub process_id: u32,
    #[serde(rename = "ParentProcessId")]
    pub parent_process_id: Option<u32>,
    #[serde(rename = "Name")]
    pub name: Option<String>,
    #[serde(rename = "ExecutablePath")]
    pub executable_path: Option<String>,
    #[serde(rename = "SessionId")]
    pub session_id: Option<i64>,
    /// CreationDate converted to epoch ms by the script; absent in older rows and tests.
    #[serde(rename = "Created", default, skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
}

impl RawCimProcess {
    /// One row of the script's JSON, read the way `parseCimRows` checked it: a row without a numeric `ProcessId` is
    /// no row, and any other field of the wrong type counts as absent.
    pub fn from_value(row: &Value) -> Option<RawCimProcess> {
        let row = row.as_object()?;
        let process_id = json_u32(row.get("ProcessId"))?;
        let text = |key: &str| row.get(key).and_then(Value::as_str).map(str::to_string);
        Some(RawCimProcess {
            process_id,
            parent_process_id: json_u32(row.get("ParentProcessId")),
            name: text("Name"),
            executable_path: text("ExecutablePath"),
            session_id: json_i64(row.get("SessionId")),
            created: json_i64(row.get("Created")),
        })
    }
}

impl<'de> Deserialize<'de> for RawCimProcess {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        RawCimProcess::from_value(&value)
            .ok_or_else(|| serde::de::Error::custom("not a process row (no numeric ProcessId)"))
    }
}

fn json_i64(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_number()?;
    if let Some(n) = number.as_i64() {
        return Some(n);
    }
    let f = number.as_f64()?;
    // `Number.isFinite`; the script emits whole numbers, anything else is cut to one.
    f.is_finite().then_some(f as i64)
}

fn json_u32(value: Option<&Value>) -> Option<u32> {
    u32::try_from(json_i64(value)?).ok()
}

/// The script's output as rows (TS `asArray`: PowerShell emits a lone row as an object, not as a one-element
/// array), without the rows that are no process rows.
///
/// PORT-NOTE: in TS the bad rows were dropped by `parseCimRows`; a typed row cannot hold them, so they go here.
pub fn raw_cim_rows(value: &Value) -> Vec<RawCimProcess> {
    match value {
        Value::Null => Vec::new(),
        Value::Array(rows) => rows.iter().filter_map(RawCimProcess::from_value).collect(),
        row => RawCimProcess::from_value(row).into_iter().collect(),
    }
}

/// The two external commands, injectable for tests.
#[async_trait]
pub trait ProcessMonitorIo: Send + Sync {
    /// Run the CIM query; resolves with raw rows, or `None` when PowerShell produced nothing.
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>>;
    /// Run `tasklist /FO CSV /NH` and resolve with its stdout.
    async fn run_tasklist(&self) -> anyhow::Result<String>;
    /// Release anything held between polls (the PowerShell worker).
    fn dispose(&self) {}
}

#[async_trait]
impl<T: ProcessMonitorIo + ?Sized> ProcessMonitorIo for Box<T> {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        (**self).query_processes().await
    }
    async fn run_tasklist(&self) -> anyhow::Result<String> {
        (**self).run_tasklist().await
    }
    fn dispose(&self) {
        (**self).dispose()
    }
}

#[async_trait]
impl<T: ProcessMonitorIo + ?Sized> ProcessMonitorIo for Arc<T> {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        (**self).query_processes().await
    }
    async fn run_tasklist(&self) -> anyhow::Result<String> {
        (**self).run_tasklist().await
    }
    fn dispose(&self) {
        (**self).dispose()
    }
}

/// CreationDate is converted to epoch milliseconds in PowerShell (ConvertTo-Json would otherwise emit its own
/// `/Date(...)/` form) so a reused pid can be told from the process that originally had it.
const CIM_SCRIPT: &str = concat!(
    "Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,Name,ExecutablePath,SessionId,CreationDate | ",
    "Select-Object ProcessId,ParentProcessId,Name,ExecutablePath,SessionId,",
    "@{n='Created';e={ if ($_.CreationDate) { [int64](([datetimeoffset]$_.CreationDate.ToUniversalTime()).ToUnixTimeMilliseconds()) } else { $null } }}"
);

const POLL_TIMEOUT_MS: u64 = 15_000;
const SLOW_POLL_MS: u64 = 5_000;
/// A worker nobody polled for this long is closed; sessions poll every 3 s so it stays warm while a game runs.
pub const WORKER_IDLE_MS: u64 = 60_000;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub async fn run_tasklist() -> anyhow::Result<String> {
    let mut command = tokio::process::Command::new("tasklist.exe");
    command
        .args(["/FO", "CSV", "/NH"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let listed = async {
        let child = command.spawn()?;
        crate::util::child_job::end_with_playout(&child);
        child.wait_with_output().await
    };
    let output = tokio::time::timeout(Duration::from_millis(POLL_TIMEOUT_MS), listed)
        .await
        .map_err(|_| anyhow!("tasklist.exe timed out after {POLL_TIMEOUT_MS} ms"))?
        .map_err(|err| anyhow!("spawn tasklist.exe: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "Command failed: tasklist.exe /FO CSV /NH\n{}",
            stderr.trim_end()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Runs the CIM query; `Value::Null` when PowerShell output nothing.
type WorkerRun = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync>;

/// The PowerShell worker in use: what the IO needs of it.
struct WorkerSlot {
    id: u64,
    run: WorkerRun,
    dispose: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct WorkerState {
    worker: Option<Arc<WorkerSlot>>,
    idle: Option<tokio::task::JoinHandle<()>>,
    next_id: u64,
}

struct WorkerIo {
    log: Logger,
    idle_ms: u64,
    state: Arc<Mutex<WorkerState>>,
}

fn release_worker(state: &Mutex<WorkerState>, log: &Logger) {
    let worker = {
        let mut state = state.lock();
        if let Some(idle) = state.idle.take() {
            idle.abort();
        }
        state.worker.take()
    };
    let Some(worker) = worker else { return };
    log.debug("process monitor: closing the idle powershell worker");
    (worker.dispose)();
}

impl WorkerIo {
    /// (Re)start the idle timer. Called with the state locked.
    fn touch(&self, state: &mut WorkerState) {
        if let Some(idle) = state.idle.take() {
            idle.abort();
        }
        let weak: Weak<Mutex<WorkerState>> = Arc::downgrade(&self.state);
        let log = self.log.clone();
        let idle_ms = self.idle_ms;
        state.idle = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(idle_ms)).await;
            if let Some(state) = weak.upgrade() {
                release_worker(&state, &log);
            }
        }));
    }

    fn start_worker(&self, id: u64) -> Arc<WorkerSlot> {
        self.log
            .debug("process monitor: starting the powershell worker");
        let worker = Arc::new(create_ps_worker(PsWorkerOptions {
            log: self.log.clone(),
            init: None,
            exe: None,
            idle_ms: None,
            keep_warm: None,
        }));
        let runner = worker.clone();
        let run: WorkerRun = Arc::new(move || {
            let worker = runner.clone();
            async move {
                let raw = worker
                    .run(
                        CIM_SCRIPT,
                        Some(PsRunOptions {
                            timeout_ms: Some(POLL_TIMEOUT_MS as _),
                        }),
                    )
                    .await?;
                Ok(raw)
            }
            .boxed()
        });
        Arc::new(WorkerSlot {
            id,
            run,
            dispose: Box::new(move || worker.dispose()),
        })
    }
}

#[async_trait]
impl ProcessMonitorIo for WorkerIo {
    async fn query_processes(&self) -> anyhow::Result<Option<Vec<RawCimProcess>>> {
        let current = {
            let mut state = self.state.lock();
            match &state.worker {
                Some(worker) => worker.clone(),
                None => {
                    state.next_id += 1;
                    let worker = self.start_worker(state.next_id);
                    state.worker = Some(worker.clone());
                    worker
                }
            }
        };
        let result = (current.run)().await;
        {
            let mut state = self.state.lock();
            if state.worker.as_ref().is_some_and(|w| w.id == current.id) {
                self.touch(&mut state);
            }
        }
        Ok(match result? {
            Value::Null => None,
            raw => Some(raw_cim_rows(&raw)),
        })
    }

    async fn run_tasklist(&self) -> anyhow::Result<String> {
        run_tasklist().await
    }

    fn dispose(&self) {
        release_worker(&self.state, &self.log);
    }
}

impl Drop for WorkerIo {
    fn drop(&mut self) {
        // PORT-NOTE: added. Nothing can poll a dropped IO again, so its worker would otherwise only end with the
        // idle timer.
        release_worker(&self.state, &self.log);
    }
}

/// Default IO: the CIM query runs in one long-lived PowerShell worker (a fresh powershell.exe costs about a
/// second per call, the warm worker answers in a fraction of that) that is started on first use and closed
/// after `idle_ms` (default [`WORKER_IDLE_MS`]) without a poll, so no PowerShell process lingers while nothing is
/// being tracked.
pub fn create_worker_io(log: &Logger, idle_ms: Option<u64>) -> Arc<dyn ProcessMonitorIo> {
    Arc::new(WorkerIo {
        log: log.clone(),
        idle_ms: idle_ms.unwrap_or(WORKER_IDLE_MS),
        state: Arc::new(Mutex::new(WorkerState::default())),
    })
}

type Run<T> = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<T>> + Send + Sync>;
/// A failed run reaches every waiter as its message (an `anyhow::Error` cannot be shared).
type Inflight<T> = Shared<BoxFuture<'static, Result<Arc<T>, String>>>;

struct CoalescedState<T> {
    inflight: Option<Inflight<T>>,
    last: Option<(Instant, Arc<T>)>,
}

/// Share one in-flight run between concurrent callers and optionally reuse a recent result. A session poll, a
/// second tracker probe and a test can all ask for the process list at once; only one PowerShell runs.
struct Coalesced<T> {
    run: Run<T>,
    state: Arc<Mutex<CoalescedState<T>>>,
}

impl<T: Send + Sync + 'static> Coalesced<T> {
    fn new(run: Run<T>) -> Self {
        Coalesced {
            run,
            state: Arc::new(Mutex::new(CoalescedState {
                inflight: None,
                last: None,
            })),
        }
    }

    async fn get(&self, max_age_ms: u64) -> anyhow::Result<Arc<T>> {
        let inflight = {
            let mut state = self.state.lock();
            if let Some((at, value)) = &state.last {
                if max_age_ms > 0 && at.elapsed() <= Duration::from_millis(max_age_ms) {
                    return Ok(value.clone());
                }
            }
            match &state.inflight {
                Some(inflight) => inflight.clone(),
                None => {
                    let run = (self.run)();
                    let weak = Arc::downgrade(&self.state);
                    let inflight: Inflight<T> = async move {
                        let result = crate::main_process::caught(run).await;
                        let state = weak.upgrade();
                        let mut state = state.as_ref().map(|s| s.lock());
                        if let Some(state) = state.as_mut() {
                            state.inflight = None;
                        }
                        match result {
                            Ok(value) => {
                                let value = Arc::new(value);
                                if let Some(state) = state.as_mut() {
                                    state.last = Some((Instant::now(), value.clone()));
                                }
                                Ok(value)
                            }
                            Err(err) => Err(err.to_string()),
                        }
                    }
                    .boxed()
                    .shared();
                    state.inflight = Some(inflight.clone());
                    // A JS promise runs to its end whoever still waits for it. Without a task of its own the run
                    // would stop when its callers go away (an ended session aborts its poll): the next caller would
                    // then join that old run, and the worker's idle timer would never start.
                    tokio::spawn(inflight.clone());
                    inflight
                }
            }
        };
        inflight.await.map_err(|message| anyhow!(message))
    }
}

struct ProcessMonitorImpl {
    log: Logger,
    io: Arc<dyn ProcessMonitorIo>,
    full: Coalesced<Vec<ProcessInfo>>,
    names: Coalesced<Vec<ProcessInfo>>,
}

/// `io`: `None` = the platform's own (the PowerShell worker; /proc on Linux).
pub fn create_process_monitor(
    log: &Logger,
    io: Option<Arc<dyn ProcessMonitorIo>>,
) -> Arc<dyn ProcessMonitor> {
    let io: Arc<dyn ProcessMonitorIo> = match io {
        Some(io) => io,
        None if cfg!(target_os = "linux") => Arc::new(create_linux_process_io(None)),
        None => create_worker_io(log, None),
    };
    let full = {
        let io = io.clone();
        let log = log.clone();
        Coalesced::new(Arc::new(move || {
            let io = io.clone();
            let log = log.clone();
            async move {
                let t0 = Instant::now();
                let rows = io.query_processes().await?;
                let ms = elapsed_ms(t0);
                let Some(rows) = rows else {
                    return Err(anyhow!(
                        "process list unavailable (PowerShell returned nothing after {ms} ms)"
                    ));
                };
                let list = parse_cim_rows(&rows);
                if list.is_empty() {
                    return Err(anyhow!(
                        "process list empty (PowerShell returned no rows after {ms} ms)"
                    ));
                }
                log_poll(&log, "cim", list.len(), ms);
                Ok(list)
            }
            .boxed()
        }))
    };
    let names = {
        let io = io.clone();
        let log = log.clone();
        Coalesced::new(Arc::new(move || {
            let io = io.clone();
            let log = log.clone();
            async move {
                let t0 = Instant::now();
                let text = io.run_tasklist().await?;
                let ms = elapsed_ms(t0);
                let list = parse_tasklist_csv(&text);
                if list.is_empty() {
                    return Err(anyhow!("tasklist returned no processes after {ms} ms"));
                }
                log_poll(&log, "tasklist", list.len(), ms);
                Ok(list)
            }
            .boxed()
        }))
    };
    Arc::new(ProcessMonitorImpl {
        log: log.clone(),
        io,
        full,
        names,
    })
}

fn elapsed_ms(t0: Instant) -> u64 {
    (t0.elapsed().as_secs_f64() * 1000.0).round() as u64
}

#[async_trait]
impl ProcessMonitor for ProcessMonitorImpl {
    async fn list(&self, options: Option<ProcessListOptions>) -> anyhow::Result<Vec<ProcessInfo>> {
        let max_age_ms = options.and_then(|o| o.max_age_ms).unwrap_or(0);
        Ok(self.full.get(max_age_ms).await?.as_ref().clone())
    }

    async fn list_names(
        &self,
        options: Option<ProcessListOptions>,
    ) -> anyhow::Result<Vec<ProcessInfo>> {
        let max_age_ms = options.and_then(|o| o.max_age_ms).unwrap_or(0);
        match self.full.get(max_age_ms).await {
            Ok(list) => Ok(list.as_ref().clone()),
            Err(err) => {
                self.log.warn(format!(
                    "process poll (cim) failed, falling back to tasklist: {err}"
                ));
                Ok(self.names.get(max_age_ms).await?.as_ref().clone())
            }
        }
    }

    fn is_pid_alive(&self, pid: u32) -> bool {
        is_pid_alive(pid)
    }

    fn dispose(&self) {
        self.io.dispose();
    }
}

fn log_poll(log: &Logger, source: &str, count: usize, ms: u64) {
    let line = format!("process poll ({source}): {count} processes in {ms} ms");
    if ms > SLOW_POLL_MS {
        log.warn(format!("{line} (slow)"));
    } else {
        log.debug(line);
    }
}

/// True while the process exists. A process that exists but belongs to someone else (access denied) still counts.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    pid_exists(pid)
}

/// What `process.kill(pid, 0)` did on Windows (libuv): open the process, then ask for its exit code.
#[cfg(windows)]
fn pid_exists(pid: u32) -> bool {
    use std::ffi::c_void;

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const STILL_ACTIVE: u32 = 259;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> *mut c_void;
        fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn GetLastError() -> u32;
    }

    // SAFETY: plain Win32 calls; the handle is checked before use and closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_QUERY_INFORMATION, 0, pid);
        if handle.is_null() {
            // EPERM: it exists. Anything else (ERROR_INVALID_PARAMETER = no such process): gone.
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut status: u32 = 0;
        let alive = if GetExitCodeProcess(handle, &mut status) == 0 {
            GetLastError() == ERROR_ACCESS_DENIED
        } else {
            status == STILL_ACTIVE
        };
        CloseHandle(handle);
        alive
    }
}

#[cfg(unix)]
fn pid_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 sends nothing; it only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(any(windows, unix)))]
fn pid_exists(_pid: u32) -> bool {
    false
}

pub fn parse_cim_rows(rows: &[RawCimProcess]) -> Vec<ProcessInfo> {
    rows.iter()
        .map(|row| ProcessInfo {
            pid: row.process_id,
            parent_pid: row.parent_process_id,
            name: row.name.clone().unwrap_or_default(),
            path: row.executable_path.clone().filter(|p| !p.is_empty()),
            session_id: row.session_id.unwrap_or(-1),
            created_at: row.created,
        })
        .collect()
}

// "Image Name","PID","Session Name","Session#","Mem Usage"; image names never contain quotes on Windows.
static TASKLIST_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^"([^"]*)","([0-9]+)","([^"]*)","([0-9]+)","([^"]*)"\s*$"#)
        .expect("the tasklist pattern is valid")
});

pub fn parse_tasklist_csv(text: &str) -> Vec<ProcessInfo> {
    let mut out = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(m) = TASKLIST_LINE.captures(line) else {
            continue;
        };
        // A number no pid or session can be: not a process line.
        let (Ok(pid), Ok(session_id)) = (m[2].parse::<u32>(), m[4].parse::<i64>()) else {
            continue;
        };
        out.push(ProcessInfo {
            pid,
            parent_pid: None,
            name: m[1].to_string(),
            path: None,
            session_id,
            created_at: None,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Predicates over a process list
// ---------------------------------------------------------------------------

/// Lower-case base name without the .exe extension: 'C:\\x\\Game.EXE' -> 'game'.
pub fn normalize_process_name(name: &str) -> String {
    // /^.*[\\/]/: up to the last separator of the first line (`.` stops at a line break).
    let first_line = name
        .find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(name.len());
    let rest = match name[..first_line].rfind(['\\', '/']) {
        Some(at) => &name[at + 1..],
        None => name,
    };
    let base = rest
        .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .to_lowercase();
    match base.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => base,
    }
}

fn user_session(p: &ProcessInfo) -> bool {
    p.session_id != 0
}

/// Processes (outside session 0) whose executable lives under `dir`; `C:\\Fallout` does not match `C:\\Fallout 2`.
pub fn find_under_dir(list: &[ProcessInfo], dir: impl AsRef<std::path::Path>) -> Vec<ProcessInfo> {
    let dir = dir.as_ref();
    if dir.as_os_str().is_empty() {
        return Vec::new();
    }
    list.iter()
        .filter(|p| user_session(p) && p.path.as_ref().is_some_and(|path| is_inside(dir, path)))
        .cloned()
        .collect()
}

pub fn is_process_under_dir(list: &[ProcessInfo], dir: impl AsRef<std::path::Path>) -> bool {
    !find_under_dir(list, dir).is_empty()
}

/// Processes (outside session 0) whose image name is one of `names` (with or without .exe, case-insensitive).
pub fn find_by_names<S: AsRef<str>>(list: &[ProcessInfo], names: &[S]) -> Vec<ProcessInfo> {
    let wanted: HashSet<String> = names
        .iter()
        .map(|n| normalize_process_name(n.as_ref()))
        .filter(|n| !n.is_empty())
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    list.iter()
        .filter(|p| user_session(p) && wanted.contains(&normalize_process_name(&p.name)))
        .cloned()
        .collect()
}

pub fn find_by_pid(list: &[ProcessInfo], pid: u32) -> Option<&ProcessInfo> {
    list.iter().find(|p| p.pid == pid)
}

/// 'Microsoft.WindowsNotepad_8wekyb3d8bbwe' -> 'Microsoft.WindowsNotepad' (the publisher hash is not in the install
/// folder's prefix).
pub fn uwp_package_name(package_family_name: &str) -> String {
    match package_family_name.rfind('_') {
        Some(at) => package_family_name[..at].to_string(),
        None => package_family_name.to_string(),
    }
}

/// Processes running from the package's WindowsApps folder, i.e. whose path contains
/// `\WindowsApps\<package name>_` (the folder is `<name>_<version>_<arch>__<publisher hash>`).
pub fn find_uwp(list: &[ProcessInfo], package_family_name: &str) -> Vec<ProcessInfo> {
    let name = uwp_package_name(package_family_name).to_lowercase();
    if name.is_empty() {
        return Vec::new();
    }
    let needle = format!("\\windowsapps\\{name}_");
    list.iter()
        .filter(|p| {
            user_session(p)
                && p.path
                    .as_ref()
                    .is_some_and(|path| normalize_path(path).contains(&needle))
        })
        .cloned()
        .collect()
}

/// Live processes (outside session 0, like every other predicate here: a game never runs as a service) that
/// descend from any of `roots` through ParentProcessId links, roots included when alive. Dead roots still link:
/// Windows keeps the creator's pid on orphaned children. Pids in `exclude` are parent-link anchors only: they are
/// walked through but never returned, which is how a pid already observed dead is kept from coming back to life on
/// an unrelated process that was handed the same pid.
pub fn find_descendants(
    list: &[ProcessInfo],
    roots: impl IntoIterator<Item = u32>,
    exclude: Option<&HashSet<u32>>,
) -> Vec<ProcessInfo> {
    let user: Vec<&ProcessInfo> = list.iter().filter(|p| user_session(p)).collect();
    let mut by_parent: HashMap<u32, Vec<&ProcessInfo>> = HashMap::new();
    for p in &user {
        match p.parent_pid {
            Some(parent) if parent != p.pid => by_parent.entry(parent).or_default().push(p),
            _ => {}
        }
    }
    let mut tracked: HashSet<u32> = roots.into_iter().collect();
    let mut frontier: Vec<u32> = tracked.iter().copied().collect();
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for pid in &frontier {
            for child in by_parent.get(pid).into_iter().flatten() {
                if tracked.insert(child.pid) {
                    next.push(child.pid);
                }
            }
        }
        frontier = next;
    }
    user.into_iter()
        .filter(|p| tracked.contains(&p.pid) && !exclude.is_some_and(|e| e.contains(&p.pid)))
        .cloned()
        .collect()
}
