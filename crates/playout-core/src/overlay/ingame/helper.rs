//! PlayOutIngame64.exe (ingame-helper/PROTOCOL.md, section 1): probes a game process, injects PlayOutOverlay64.dll
//! into it and waits for it to end. It ships unpacked beside the app (resources\ingame). Every command prints one
//! JSON line. A missing helper only means the in-game overlay is unavailable: the window overlay is used, with no
//! error.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::sync::CancellationToken;

use crate::logger::Logger;

pub const HELPER_EXE: &str = "PlayOutIngame64.exe";
pub const OVERLAY_DLL: &str = "PlayOutOverlay64.dll";

/// probe and inject are quick; one that hangs is given up on after this long.
pub const PROBE_TIMEOUT_MS: u64 = 5_000;
/// inject waits up to 5 s for the remote thread and 10 s for the DLL to read its mapping.
pub const INJECT_TIMEOUT_MS: u64 = 20_000;
/// peerparty-invite waits 1.5 s for a game's answer.
pub const PEERPARTY_INVITE_TIMEOUT_MS: u64 = 5_000;

/// `execFile`'s `maxBuffer`: a helper that prints more than this is stopped.
const MAX_BUFFER: usize = 1024 * 1024;

/// How many kernel drivers, processes and target modules the helper looked at for anti-cheat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeChecked {
    pub drivers: i64,
    pub processes: i64,
    pub modules: i64,
}

/// A probe that worked (`ProbeResult` with `ok: true`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOk {
    pub pid: i64,
    pub arch: String,
    pub elevated: bool,
    pub protected: bool,
    pub app_container: bool,
    pub anti_cheat: Vec<String>,
    pub graphics: Vec<String>,
    pub injected: bool,
    pub exe: String,
    /// How many kernel drivers, processes and target modules the helper looked at for anti-cheat; `None` when it
    /// did not say. A source it could not read (0) leaves anti-cheat unknown.
    pub checked: Option<ProbeChecked>,
}

/// A helper command that failed (`ok: false`): what went wrong, and at which step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperFailure {
    pub pid: i64,
    pub error: String,
    pub step: String,
}

/// PORT-NOTE: the TS unions were told apart by their `ok` field; here by the variant (`Ok` is `ok: true`).
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeResult {
    Ok(ProbeOk),
    Failed(HelperFailure),
}

impl ProbeResult {
    pub fn ok(&self) -> bool {
        matches!(self, ProbeResult::Ok(_))
    }

    pub fn pid(&self) -> i64 {
        match self {
            ProbeResult::Ok(probe) => probe.pid,
            ProbeResult::Failed(failure) => failure.pid,
        }
    }
}

/// `InjectResult.step` of an injection that worked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InjectStep {
    Done,
    Already,
}

impl InjectStep {
    pub const fn as_str(&self) -> &'static str {
        match self {
            InjectStep::Done => "done",
            InjectStep::Already => "already",
        }
    }
}

impl std::str::FromStr for InjectStep {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "done" => Ok(InjectStep::Done),
            "already" => Ok(InjectStep::Already),
            _ => Err(anyhow::anyhow!("unknown inject step '{s}'")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InjectResult {
    Ok { pid: i64, step: InjectStep },
    Failed(HelperFailure),
}

impl InjectResult {
    pub fn ok(&self) -> bool {
        matches!(self, InjectResult::Ok { .. })
    }

    pub fn pid(&self) -> i64 {
        match self {
            InjectResult::Ok { pid, .. } => *pid,
            InjectResult::Failed(failure) => failure.pid,
        }
    }
}

/// `peerparty-invite` (PROTOCOL.md, section 1): whether a PeerParty game took the invite (`taken`), or why the
/// helper could not ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPartyInviteAnswer {
    Ok { taken: bool },
    Failed { error: String },
}

impl PeerPartyInviteAnswer {
    pub fn ok(&self) -> bool {
        matches!(self, PeerPartyInviteAnswer::Ok { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectOptions {
    pub pid: i64,
    /// Absolute path of PlayOutOverlay64.dll.
    pub dll: PathBuf,
    pub pipe: String,
    pub token: String,
    pub playout_pid: i64,
}

/// What a helper command ended with: its exit code (`None`: it could not start, timed out or was killed) and what
/// it printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelperOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub error: Option<String>,
}

/// A running helper command (a fake in tests).
pub struct HelperRun {
    /// Exit code and what it printed.
    pub done: BoxFuture<'static, HelperOutput>,
    pub kill: Arc<dyn Fn() + Send + Sync>,
}

/// `(file, args, timeout_ms)`; a timeout of 0 is none.
pub type HelperRunner = Arc<dyn Fn(&Path, &[String], u64) -> HelperRun + Send + Sync>;

/// Whether a file is there.
pub type HelperExists = Arc<dyn Fn(&Path) -> BoxFuture<'static, bool> + Send + Sync>;

pub struct IngameHelperDeps {
    pub log: Logger,
    /// The folder holding PlayOutIngame64.exe and PlayOutOverlay64.dll (resources\ingame, unpacked).
    pub dir: PathBuf,
    /// Tests.
    pub run: Option<HelperRunner>,
    pub exists: Option<HelperExists>,
}

#[async_trait]
pub trait IngameHelper: Send + Sync {
    /// Both files are there (checked once, then remembered while true).
    async fn available(&self) -> bool;
    /// The DLL's absolute path.
    fn dll(&self) -> PathBuf;
    /// `None` when the helper is missing or gave no answer.
    async fn probe(&self, pid: i64) -> Option<ProbeResult>;
    async fn inject(&self, options: InjectOptions) -> Option<InjectResult>;
    /// Resolves with the process's exit code once it ends (`None`: unknown, or the helper is missing / was
    /// stopped).
    async fn watch(&self, pid: i64) -> Option<i64>;
    /// Ask the PeerParty game last in front to invite everyone on the LAN (PeerParty's named events); `None` when
    /// the helper is missing or gave no answer.
    async fn peer_party_invite(&self) -> Option<PeerPartyInviteAnswer>;
    /// Stop every watch still running (quitting PlayOut).
    fn dispose(&self);
}

/// Reads `pipe` to its end into `buffer`; fails with the stream's `name` when it printed more than [`MAX_BUFFER`] (the
/// rest is not read).
async fn read_limited<R: AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buffer: &mut Vec<u8>,
    name: &'static str,
) -> Result<(), &'static str> {
    let Some(pipe) = pipe.as_mut() else {
        return Ok(());
    };
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => {
                let room = MAX_BUFFER.saturating_sub(buffer.len());
                if n > room {
                    buffer.extend_from_slice(&chunk[..room]);
                    return Err(name);
                }
                buffer.extend_from_slice(&chunk[..n]);
            }
        }
    }
}

enum RunEnd {
    Exited(std::io::Result<std::process::ExitStatus>),
    /// The stream that printed too much.
    Overflow(&'static str),
    Timeout,
    Killed,
}

/// `execFile(file, args, { windowsHide, timeout, maxBuffer: 1 MiB, encoding: 'utf8' })`.
fn default_run(file: &Path, args: &[String], timeout_ms: u64) -> HelperRun {
    let failed = |error: String| HelperRun {
        done: futures::future::ready(HelperOutput {
            code: None,
            stdout: String::new(),
            error: Some(error),
        })
        .boxed(),
        kill: Arc::new(|| {}),
    };
    // The command is started now, not when `done` is first awaited: it needs the runtime for that.
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return failed("no async runtime to run the helper in".to_string());
    };
    let mut command = tokio::process::Command::new(file);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        /// CREATE_NO_WINDOW (`windowsHide: true`).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return failed(err.to_string()),
    };
    crate::util::child_job::end_with_playout(&child);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let described = format!("Command failed: {} {}", file.display(), args.join(" "));
    let task = runtime.spawn(async move {
        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let end = {
            let work = async {
                // The first stream that prints too much ends it: a helper stuck on that full pipe never closes the other.
                let read = tokio::try_join!(
                    read_limited(&mut out_pipe, &mut out, "stdout"),
                    read_limited(&mut err_pipe, &mut err, "stderr")
                );
                if let Err(stream) = read {
                    return RunEnd::Overflow(stream);
                }
                RunEnd::Exited(child.wait().await)
            };
            let deadline = async {
                if timeout_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await
                } else {
                    futures::future::pending::<()>().await
                }
            };
            tokio::select! {
                end = work => end,
                _ = deadline => RunEnd::Timeout,
                _ = stop.cancelled() => RunEnd::Killed,
            }
        };
        let stdout = String::from_utf8_lossy(&out).into_owned();
        // Node's message: the command, then what it wrote to stderr.
        let described = format!("{described}\n{}", String::from_utf8_lossy(&err));
        match end {
            RunEnd::Exited(Ok(status)) => match status.code() {
                Some(0) => HelperOutput {
                    code: Some(0),
                    stdout,
                    error: None,
                },
                code => HelperOutput {
                    code,
                    stdout,
                    error: Some(described),
                },
            },
            RunEnd::Exited(Err(err)) => HelperOutput {
                code: None,
                stdout,
                error: Some(err.to_string()),
            },
            RunEnd::Overflow(stream) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                HelperOutput {
                    code: None,
                    stdout,
                    error: Some(format!("{stream} maxBuffer length exceeded")),
                }
            }
            RunEnd::Timeout | RunEnd::Killed => {
                // Already gone is fine.
                let _ = child.start_kill();
                let _ = child.wait().await;
                HelperOutput {
                    code: None,
                    stdout,
                    error: Some(described),
                }
            }
        }
    });
    HelperRun {
        done: async move {
            task.await.unwrap_or_else(|err| HelperOutput {
                code: None,
                stdout: String::new(),
                error: Some(err.to_string()),
            })
        }
        .boxed(),
        kill: Arc::new(move || cancel.cancel()),
    }
}

fn default_exists(path: &Path) -> BoxFuture<'static, bool> {
    let path = path.to_path_buf();
    async move { tokio::fs::metadata(&path).await.is_ok() }.boxed()
}

/// The helper's answer: the last line of stdout that is a JSON object, or `None`.
pub fn parse_helper_line(stdout: &str) -> Option<Map<String, Value>> {
    // `/\r?\n/`, then `trim()`: a lone '\r' is trimmed away with the other white space.
    let lines: Vec<&str> = stdout
        .split('\n')
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .collect();
    for line in lines.iter().rev() {
        // Not an object, or not JSON: the next line up.
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(line) {
            return Some(map);
        }
    }
    None
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|s| s.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn text(json: &Map<String, Value>, key: &str, fallback: &str) -> String {
    json.get(key)
        .and_then(Value::as_str)
        .unwrap_or(fallback)
        .to_string()
}

/// The probe's `checked` counts, or `None` when any is missing.
fn checked_of(value: Option<&Value>) -> Option<ProbeChecked> {
    let v = value?.as_object()?;
    let n = |key: &str| {
        v.get(key)?
            .as_f64()
            .filter(|x| x.is_finite() && *x >= 0.0)
            // A count below 1 is "nothing read" (0), as the gate compares it with 0.
            .map(|x| x as i64)
    };
    Some(ProbeChecked {
        drivers: n("drivers")?,
        processes: n("processes")?,
        modules: n("modules")?,
    })
}

/// A probe answer with its fields checked; an answer missing any of them counts as a failure.
pub fn parse_probe(json: Option<&Map<String, Value>>, pid: i64) -> Option<ProbeResult> {
    let json = json?;
    if json.get("ok") != Some(&Value::Bool(true)) {
        return Some(ProbeResult::Failed(HelperFailure {
            pid,
            error: text(json, "error", "unknown error"),
            step: text(json, "step", "unknown"),
        }));
    }
    let bool_of = |k: &str| json.get(k).and_then(Value::as_bool);
    let incomplete = || {
        Some(ProbeResult::Failed(HelperFailure {
            pid,
            error: "incomplete probe answer".to_string(),
            step: "parse".to_string(),
        }))
    };
    let (Some(arch), Some(elevated), Some(protected), Some(app_container)) = (
        json.get("arch").and_then(Value::as_str),
        bool_of("elevated"),
        bool_of("protected"),
        bool_of("appContainer"),
    ) else {
        return incomplete();
    };
    if !json.get("antiCheat").is_some_and(Value::is_array)
        || !json.get("graphics").is_some_and(Value::is_array)
    {
        return incomplete();
    }
    Some(ProbeResult::Ok(ProbeOk {
        pid,
        arch: arch.to_string(),
        elevated,
        protected,
        app_container,
        anti_cheat: strings(json.get("antiCheat")),
        graphics: strings(json.get("graphics")),
        injected: json.get("injected") == Some(&Value::Bool(true)),
        exe: text(json, "exe", ""),
        checked: checked_of(json.get("checked")),
    }))
}

pub fn parse_inject(json: Option<&Map<String, Value>>, pid: i64) -> Option<InjectResult> {
    let json = json?;
    if json.get("ok") == Some(&Value::Bool(true)) {
        let step = match json.get("step").and_then(Value::as_str) {
            Some("done") => Some(InjectStep::Done),
            Some("already") => Some(InjectStep::Already),
            _ => None,
        };
        if let Some(step) = step {
            return Some(InjectResult::Ok { pid, step });
        }
    }
    Some(InjectResult::Failed(HelperFailure {
        pid,
        error: text(json, "error", "unknown error"),
        step: text(json, "step", "unknown"),
    }))
}

/// A peerparty-invite answer with its fields checked; anything else counts as no answer.
pub fn parse_peer_party_invite(json: Option<&Map<String, Value>>) -> Option<PeerPartyInviteAnswer> {
    let json = json?;
    if json.get("ok") == Some(&Value::Bool(true)) {
        return json
            .get("taken")
            .and_then(Value::as_bool)
            .map(|taken| PeerPartyInviteAnswer::Ok { taken });
    }
    Some(PeerPartyInviteAnswer::Failed {
        error: text(json, "error", "unknown error"),
    })
}

/// JS's `x >>> 0`.
fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() {
        return 0;
    }
    x.trunc().rem_euclid(4_294_967_296.0) as u32
}

struct Helper {
    log: Logger,
    dir: PathBuf,
    run: HelperRunner,
    exists: HelperExists,
    exe: PathBuf,
    dll: PathBuf,
    present: AtomicBool,
    missing_logged: AtomicBool,
    next_watch: AtomicU64,
    watches: Mutex<HashMap<u64, Arc<dyn Fn() + Send + Sync>>>,
}

/// Takes a watch off the list when it ends, however it ends (TS's `finally`).
struct WatchGuard<'a> {
    helper: &'a Helper,
    id: u64,
}

impl Drop for WatchGuard<'_> {
    fn drop(&mut self) {
        self.helper.watches.lock().remove(&self.id);
    }
}

impl Helper {
    async fn command(&self, args: Vec<String>, timeout_ms: u64) -> Option<Map<String, Value>> {
        if !self.available().await {
            return None;
        }
        let r = (self.run)(&self.exe, &args, timeout_ms).done.await;
        let json = parse_helper_line(&r.stdout);
        if json.is_none() {
            let code = match r.code {
                // Node gives a Windows exit code unsigned (0xC0000005 is 3221225477).
                Some(code) => (code as u32).to_string(),
                None => "null".to_string(),
            };
            self.log.warn(format!(
                "ingame helper {} gave no answer (code {code}): {}",
                args.first().map(String::as_str).unwrap_or(""),
                r.error.as_deref().unwrap_or("")
            ));
        }
        json
    }
}

#[async_trait]
impl IngameHelper for Helper {
    async fn available(&self) -> bool {
        if self.present.load(Ordering::SeqCst) {
            return true;
        }
        let (a, b) = tokio::join!((self.exists)(&self.exe), (self.exists)(&self.dll));
        let present = a && b;
        self.present.store(present, Ordering::SeqCst);
        if !present && !self.missing_logged.swap(true, Ordering::SeqCst) {
            self.log.info(format!(
                "in-game overlay unavailable: {} not found in {}",
                if a { OVERLAY_DLL } else { HELPER_EXE },
                self.dir.display()
            ));
        }
        present
    }

    fn dll(&self) -> PathBuf {
        self.dll.clone()
    }

    async fn probe(&self, pid: i64) -> Option<ProbeResult> {
        let args = vec!["probe".to_string(), "--pid".to_string(), pid.to_string()];
        parse_probe(self.command(args, PROBE_TIMEOUT_MS).await.as_ref(), pid)
    }

    async fn inject(&self, o: InjectOptions) -> Option<InjectResult> {
        let args = vec![
            "inject".to_string(),
            "--pid".to_string(),
            o.pid.to_string(),
            "--dll".to_string(),
            o.dll.to_string_lossy().into_owned(),
            "--pipe".to_string(),
            o.pipe.clone(),
            "--token".to_string(),
            o.token.clone(),
            "--playout-pid".to_string(),
            o.playout_pid.to_string(),
        ];
        parse_inject(self.command(args, INJECT_TIMEOUT_MS).await.as_ref(), o.pid)
    }

    async fn watch(&self, pid: i64) -> Option<i64> {
        if !self.available().await {
            return None;
        }
        let args = vec!["watch".to_string(), "--pid".to_string(), pid.to_string()];
        let r = (self.run)(&self.exe, &args, 0);
        let id = self.next_watch.fetch_add(1, Ordering::Relaxed);
        self.watches.lock().insert(id, r.kill.clone());
        let _guard = WatchGuard { helper: self, id };
        let output = r.done.await;
        let json = parse_helper_line(&output.stdout)?;
        let code = json.get("exitCode")?.as_f64()?;
        code.is_finite().then(|| i64::from(to_uint32(code)))
    }

    async fn peer_party_invite(&self) -> Option<PeerPartyInviteAnswer> {
        parse_peer_party_invite(
            self.command(
                vec!["peerparty-invite".to_string()],
                PEERPARTY_INVITE_TIMEOUT_MS,
            )
            .await
            .as_ref(),
        )
    }

    fn dispose(&self) {
        // Taken out first: a kill may end its watch at once, which takes its own entry off the list.
        let watches: Vec<_> = self.watches.lock().drain().map(|(_, kill)| kill).collect();
        for kill in watches {
            kill();
        }
    }
}

pub fn create_ingame_helper(deps: IngameHelperDeps) -> Arc<dyn IngameHelper> {
    let run: HelperRunner = deps.run.unwrap_or_else(|| Arc::new(default_run));
    let exists: HelperExists = deps.exists.unwrap_or_else(|| Arc::new(default_exists));
    Arc::new(Helper {
        exe: deps.dir.join(HELPER_EXE),
        dll: deps.dir.join(OVERLAY_DLL),
        log: deps.log,
        dir: deps.dir,
        run,
        exists,
        present: AtomicBool::new(false),
        missing_logged: AtomicBool::new(false),
        next_watch: AtomicU64::new(1),
        watches: Mutex::new(HashMap::new()),
    })
}
