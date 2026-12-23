//! PlayOut's side of the power helper's pipe. Requests are sent one at a time. PlayOut never starts the helper: its
//! scheduled task runs it as SYSTEM from boot (and the install starts it), so a missing pipe means the helper is not
//! running. The pipe is retried for a few seconds (the helper compiles its C# when it starts, e.g. right after boot
//! or an install), then the request fails with not_running_message().

use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use playout_shared::translate_vars;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::helper::protocol::{
    clean_pids, encode_request, helper_pipe_path, mem_trim_request, parse_fps, parse_info,
    parse_mem_result, parse_mem_start, parse_response, parse_rtss_limit, parse_rtss_restore,
    parse_rtss_self, rtss_limit_request, rtss_self_request, FpsReading, HelperInfo,
    HelperMemoryBusyError, HelperMemoryResult, HelperRequest, HelperResponse, LineDecoder,
    MemoryTrimOptions, RtssLimitResult,
};
use crate::i18n::t_main;
use crate::logger::Logger;

pub fn not_running_message() -> String {
    t_main("mainPerformance.helper.notRunning", None)
}

/// The helper's pipe as the client uses it: a byte stream both ways (node's `net.Socket`).
pub trait HelperStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> HelperStream for T {}

/// Opens the pipe at a path (`HelperClientDeps::connect`). An error of kind NotFound, ConnectionRefused, BrokenPipe
/// or ConnectionReset means the pipe is not there (yet): the client tries again.
pub type HelperConnect =
    Arc<dyn Fn(String) -> BoxFuture<'static, io::Result<Box<dyn HelperStream>>> + Send + Sync>;

#[derive(Clone)]
pub struct HelperClientDeps {
    /// The signed-in user's SID (the pipe's name).
    pub sid: String,
    pub log: Logger,
    /// Tests: another pipe path.
    pub pipe_path: Option<String>,
    pub connect: Option<HelperConnect>,
    /// How long a missing pipe is retried before not_running_message(). Default 3 s.
    pub connect_wait_ms: Option<u64>,
    /// How long one request may take (Intel's info samples the energy counter for 250 ms). Default 15 s.
    pub request_timeout_ms: Option<u64>,
    /// Delay between connection attempts while the helper starts. Default 500 ms.
    pub retry_ms: Option<u64>,
    /// How often a running memory cleanup is asked for its result. Default 500 ms.
    pub memory_poll_ms: Option<u64>,
    /// How long a memory cleanup may run before memory_trim gives up on it. Default 45 s.
    pub memory_timeout_ms: Option<u64>,
}

impl Default for HelperClientDeps {
    fn default() -> Self {
        HelperClientDeps {
            sid: String::new(),
            log: Logger::silent(),
            pipe_path: None,
            connect: None,
            connect_wait_ms: None,
            request_timeout_ms: None,
            retry_ms: None,
            memory_poll_ms: None,
            memory_timeout_ms: None,
        }
    }
}

/// `set`'s answer: the limits now in force, when the helper said them.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HelperSetResult {
    pub watts: Option<f64>,
    pub boost_watts: Option<f64>,
}

/// `rtss_self`'s answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtssSelfResult {
    pub changed: bool,
}

/// `rtss_restore`'s answer: how many profiles were put back.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtssRestoreResult {
    pub restored: i64,
}

/// The optional parts of [`HelperClient`]. In TS these were optional methods (`client.fpsStart?`), and callers
/// checked that they exist before relying on them; here a client says which ones it has through
/// [`HelperClient::supports`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HelperClientFeature {
    /// `wait_until_running`.
    WaitUntilRunning,
    /// Protocol 2: `fps_start`, `fps`, `fps_stop`.
    Fps,
    /// Protocol 3: `rtss_limit`, `rtss_self`, `rtss_restore`.
    Rtss,
    /// Protocol 4: `memory_trim`.
    MemoryTrim,
}

fn unsupported(method: &str) -> anyhow::Error {
    anyhow!("This power helper client has no {method}")
}

/// PORT-NOTE: the TS interface's optional methods are default methods here that fail; `supports()` tells which a
/// client really has (the client of [`create_helper_client`] has all of them). `memory_trim`'s
/// `options: MemoryTrimOptions & { timeoutMs? }` is two parameters: the protocol's options, and the timeout.
#[async_trait]
pub trait HelperClient: Send + Sync {
    /// Which optional methods this client has (the TS `client.method !== undefined`).
    fn supports(&self, feature: HelperClientFeature) -> bool {
        let _ = feature;
        false
    }
    /// Wait up to `timeout_ms` for the pipe (after an install started the task); fails with not_running_message().
    async fn wait_until_running(&self, timeout_ms: u64) -> anyhow::Result<()> {
        let _ = timeout_ms;
        Err(unsupported("wait_until_running"))
    }
    async fn request(&self, req: HelperRequest) -> anyhow::Result<HelperResponse>;
    async fn info(&self) -> anyhow::Result<HelperInfo>;
    /// Resolves with the limits now in force; fails with the helper's error.
    async fn set(
        &self,
        watts: Option<f64>,
        boost_watts: Option<f64>,
    ) -> anyhow::Result<HelperSetResult>;
    async fn restore(&self) -> anyhow::Result<()>;
    /// Protocol 2: start the helper's PresentMon for these pids (replacing an earlier start).
    async fn fps_start(&self, pids: &[i64]) -> anyhow::Result<()> {
        let _ = pids;
        Err(unsupported("fps_start"))
    }
    /// Protocol 2: the busiest pid's frame rate over the last ~1.5 s.
    async fn fps(&self) -> anyhow::Result<FpsReading> {
        Err(unsupported("fps"))
    }
    /// Protocol 2: stop the helper's PresentMon.
    async fn fps_stop(&self) -> anyhow::Result<()> {
        Err(unsupported("fps_stop"))
    }
    /// Protocol 3: RivaTuner's per-program profile <exe>.cfg gets [Framerate] Limit=fps (0 puts back what was there
    /// before PlayOut's first change, or deletes the file PlayOut created). Never the global profile.
    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult> {
        let _ = (exe, fps);
        Err(unsupported("rtss_limit"))
    }
    /// Protocol 3: <exe>.cfg gets [Hooking] EnableHooking=0 (PlayOut's own overlay is never hooked by RTSS).
    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult> {
        let _ = exe;
        Err(unsupported("rtss_self"))
    }
    /// Protocol 3: every limit and hooking exclusion PlayOut wrote put back (before the helper is removed).
    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult> {
        Err(unsupported("rtss_restore"))
    }
    /// Protocol 4: a system-wide memory cleanup (helper/csharp.rs Mem): the working sets of `pids`, Windows' modified
    /// and standby lists, memory combining. The helper runs it in the background; this starts it and asks for the
    /// result until it has ended. Fails when the helper refuses it, loses it or has not ended it after `timeout_ms`:
    /// with a HelperMemoryBusyError whenever a cleanup is, or may still be, running in the helper (it was busy, or
    /// the one started here was not seen to end), with any other error when it did not start one.
    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        let _ = (pids, options, timeout_ms);
        Err(unsupported("memory_trim"))
    }
    fn close(&self);
}

/// The errors that mean "the pipe is not there" (node's ENOENT, ECONNREFUSED, EPIPE, ECONNRESET).
fn not_there(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
    )
}

/// `net.connect(path)`: a named pipe on Windows, a Unix socket elsewhere (the tests).
#[cfg(windows)]
async fn net_connect(path: String) -> io::Result<Box<dyn HelperStream>> {
    use tokio::net::windows::named_pipe::ClientOptions;
    /// Every instance of the pipe is serving someone else.
    const ERROR_PIPE_BUSY: i32 = 231;
    // libuv waits for a busy pipe (WaitNamedPipe, 30 s) before it gives up; so does this.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match ClientOptions::new().open(&path) {
            Ok(client) => return Ok(Box::new(client)),
            Err(err)
                if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
async fn net_connect(path: String) -> io::Result<Box<dyn HelperStream>> {
    let stream = tokio::net::UnixStream::connect(&path).await?;
    Ok(Box::new(stream))
}

#[cfg(not(any(windows, unix)))]
async fn net_connect(_path: String) -> io::Result<Box<dyn HelperStream>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no local pipes on this platform",
    ))
}

/// An open pipe and the partial line read from it so far.
struct Connection {
    stream: Box<dyn HelperStream>,
    decoder: LineDecoder,
}

/// The client [`create_helper_client`] makes.
///
/// PORT-NOTE: the TS kept a socket with event handlers, one waiting request and a promise chain. Here the lock
/// around the connection is the chain (tokio's Mutex is first come, first served) and the request that holds it
/// reads the pipe itself. As in TS, a request goes on to its end when its caller stops waiting for it (each one is
/// its own task): dropped half-way, its answer would be read as the next request's. The differences:
/// - a line the helper sends while nobody waits is thrown away just before the next request is written (TS threw it
///   away as it came);
/// - a pipe the helper closed between two requests is noticed at the next request, which then reconnects (TS
///   noticed at once);
/// - `wait_until_running` waits its turn behind a request in flight (TS connected beside it);
/// - `close()` also fails a request that was still connecting when it was called (TS let that one through).
pub struct PipeHelperClient {
    inner: Arc<PipeInner>,
    memory_poll: Duration,
    memory_timeout: Duration,
}

struct PipeInner {
    path: String,
    connect: HelperConnect,
    connect_wait: Duration,
    request_timeout: Duration,
    retry: Duration,
    log: Logger,
    conn: Arc<tokio::sync::Mutex<Option<Connection>>>,
    closed: CancellationToken,
}

impl PipeInner {
    fn client_closed() -> anyhow::Error {
        anyhow!(t_main("mainPerformance.helper.clientClosed", None))
    }

    /// Reads what the pipe has ready without waiting. False when the pipe turned out closed or broken (TS: the
    /// socket's 'close' / 'error' events), or sent a line that is too long.
    fn drain(conn: &mut Connection) -> bool {
        let mut buf = [0u8; 4096];
        loop {
            match conn.stream.read(&mut buf).now_or_never() {
                None => return true,
                Some(Ok(0)) | Some(Err(_)) => return false,
                Some(Ok(n)) => {
                    // Lines nobody waits for are dropped.
                    if conn.decoder.push(&buf[..n]).is_err() {
                        return false;
                    }
                }
            }
        }
    }

    /// Connect, retrying a missing pipe until `wait` has passed.
    async fn ensure(&self, slot: &mut Option<Connection>, wait: Duration) -> anyhow::Result<()> {
        if let Some(conn) = slot.as_mut() {
            if Self::drain(conn) {
                return Ok(());
            }
            *slot = None;
        }
        let deadline = Instant::now() + wait;
        loop {
            match (self.connect)(self.path.clone()).await {
                Ok(stream) => {
                    *slot = Some(Connection {
                        stream,
                        decoder: LineDecoder::new(),
                    });
                    return Ok(());
                }
                Err(err) => {
                    if !not_there(&err) {
                        return Err(err.into());
                    }
                }
            }
            if Instant::now() + self.retry > deadline {
                break;
            }
            tokio::time::sleep(self.retry).await;
        }
        self.log
            .warn("performance: the power helper pipe is not there");
        Err(anyhow!(not_running_message()))
    }

    /// Writes one request and reads until its answer's line is there.
    async fn exchange(conn: &mut Connection, request: &[u8]) -> anyhow::Result<String> {
        conn.stream.write_all(request).await?;
        conn.stream.flush().await?;
        let mut buf = [0u8; 4096];
        loop {
            let n = match conn.stream.read(&mut buf).await {
                Ok(n) => n,
                // Reading a pipe whose other end is gone: the end of the stream (as libuv reports it).
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => 0,
                Err(err) => return Err(err.into()),
            };
            if n == 0 {
                return Err(anyhow!(t_main(
                    "mainPerformance.helper.connectionClosed",
                    None
                )));
            }
            // Of several lines in one chunk the first is the answer; the rest have no one waiting.
            if let Some(line) = conn.decoder.push(&buf[..n])?.into_iter().next() {
                return Ok(line);
            }
        }
    }

    /// One request, whose turn it is (it holds the connection): the answer's line, not parsed yet.
    async fn send_line(
        &self,
        slot: &mut Option<Connection>,
        request: &str,
    ) -> anyhow::Result<String> {
        if self.closed.is_cancelled() {
            return Err(Self::client_closed());
        }
        self.ensure(slot, self.connect_wait).await?;
        let outcome = match slot.as_mut() {
            Some(conn) => {
                tokio::select! {
                    biased;
                    _ = self.closed.cancelled() => Err(Self::client_closed()),
                    _ = tokio::time::sleep(self.request_timeout) => {
                        Err(anyhow!(t_main("mainPerformance.helper.noAnswer", None)))
                    }
                    line = Self::exchange(conn, request.as_bytes()) => line,
                }
            }
            None => Err(anyhow!(not_running_message())),
        };
        // Whatever went wrong, this connection is not used again (TS drop()); nor is one of a client closed since.
        if outcome.is_err() || self.closed.is_cancelled() {
            *slot = None;
        }
        outcome
    }
}

impl PipeHelperClient {
    /// One request, in its turn, as its own task: it is sent and its answer read whether or not the caller still
    /// waits.
    async fn send_line(&self, req: &HelperRequest) -> anyhow::Result<String> {
        let request = encode_request(req);
        let mut turn = Box::pin(self.inner.conn.clone().lock_owned());
        // Its place in the queue is taken here, not when the task first runs: requests go out in the order they
        // were made.
        let ready = turn.as_mut().now_or_never();
        let inner = self.inner.clone();
        let task = crate::main_process::spawn_awaited(async move {
            let mut slot = match ready {
                Some(slot) => slot,
                None => turn.await,
            };
            inner.send_line(&mut slot, &request).await
        });
        // The task only fails to join when the runtime is going away.
        task.await.unwrap_or_else(|err| Err(err.into()))
    }

    async fn send(&self, req: &HelperRequest) -> anyhow::Result<HelperResponse> {
        let line = self.send_line(req).await?;
        parse_response(&line)
    }

    /// A request whose answer only has to be `ok` (or is read field by field): the answer's object, or the helper's
    /// error.
    ///
    /// PORT-NOTE: TS read `res.ok` / `res.error` / `res.watts` off the parsed HelperResponse. Here the line is
    /// checked by parse_response (same errors) and then read as plain JSON, so this file does not depend on how
    /// HelperResponse stores its fields.
    async fn send_ok(&self, req: &HelperRequest) -> anyhow::Result<Map<String, Value>> {
        let line = self.send_line(req).await?;
        parse_response(&line)?;
        let object = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Object(object)) => object,
            _ => return Err(anyhow!(t_main("mainPerformance.helper.unexpected", None))),
        };
        if object.get("ok") != Some(&Value::Bool(true)) {
            return Err(match object.get("error") {
                Some(Value::String(error)) => anyhow!(error.clone()),
                _ => anyhow!(t_main("mainPerformance.helper.failed", None)),
            });
        }
        Ok(object)
    }
}

#[async_trait]
impl HelperClient for PipeHelperClient {
    fn supports(&self, _feature: HelperClientFeature) -> bool {
        true
    }

    async fn wait_until_running(&self, timeout_ms: u64) -> anyhow::Result<()> {
        if self.inner.closed.is_cancelled() {
            return Err(PipeInner::client_closed());
        }
        let mut slot = self.inner.conn.lock().await;
        self.inner
            .ensure(&mut slot, Duration::from_millis(timeout_ms))
            .await
    }

    async fn request(&self, req: HelperRequest) -> anyhow::Result<HelperResponse> {
        self.send(&req).await
    }

    async fn info(&self) -> anyhow::Result<HelperInfo> {
        parse_info(&self.send(&HelperRequest::Info).await?)
    }

    async fn set(
        &self,
        watts: Option<f64>,
        boost_watts: Option<f64>,
    ) -> anyhow::Result<HelperSetResult> {
        let o = self
            .send_ok(&HelperRequest::Set { watts, boost_watts })
            .await?;
        Ok(HelperSetResult {
            watts: o.get("watts").and_then(Value::as_f64),
            boost_watts: o.get("boostWatts").and_then(Value::as_f64),
        })
    }

    async fn restore(&self) -> anyhow::Result<()> {
        self.send_ok(&HelperRequest::Restore).await?;
        Ok(())
    }

    async fn fps_start(&self, pids: &[i64]) -> anyhow::Result<()> {
        let clean = clean_pids(pids);
        if clean.is_empty() {
            return Err(anyhow!(t_main("mainPerformance.fps.noProcesses", None)));
        }
        self.send_ok(&HelperRequest::FpsStart { pids: clean })
            .await?;
        Ok(())
    }

    async fn fps(&self) -> anyhow::Result<FpsReading> {
        parse_fps(&self.send(&HelperRequest::Fps).await?)
    }

    async fn fps_stop(&self) -> anyhow::Result<()> {
        self.send_ok(&HelperRequest::FpsStop).await?;
        Ok(())
    }

    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult> {
        let req = rtss_limit_request(exe, fps)?;
        parse_rtss_limit(&self.send(&req).await?, exe, fps)
    }

    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult> {
        let req = rtss_self_request(exe)?;
        let answer = parse_rtss_self(&self.send(&req).await?)?;
        Ok(RtssSelfResult {
            changed: answer.changed,
        })
    }

    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult> {
        let answer = parse_rtss_restore(&self.send(&HelperRequest::RtssRestore).await?)?;
        Ok(RtssRestoreResult {
            restored: answer.restored as i64,
        })
    }

    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        let req = mem_trim_request(pids, options)?;
        let id = parse_mem_start(&self.send(&req).await?)?.id;
        // From here the helper is cleaning up on its own thread: whatever goes wrong, it may still be at it.
        let deadline = Instant::now()
            + timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(self.memory_timeout);
        loop {
            tokio::time::sleep(self.memory_poll).await;
            let polled = match self.send(&HelperRequest::MemResult).await {
                Ok(res) => parse_mem_result(&res),
                Err(err) => Err(err),
            };
            let state = match polled {
                Ok(state) => state,
                Err(err) => {
                    let message = t_main(
                        "mainPerformance.memory.helperNotReported",
                        Some(&translate_vars! { "error" => err.to_string() }),
                    );
                    return Err(HelperMemoryBusyError::new(message, Some(err)).into());
                }
            };
            // Another cleanup's id: the helper restarted, or someone else started one.
            if state.id != id {
                return Err(HelperMemoryBusyError::new(
                    t_main("mainPerformance.memory.helperLost", None),
                    None,
                )
                .into());
            }
            if !state.running {
                return match state.result {
                    Some(result) => Ok(result),
                    None => Err(HelperMemoryBusyError::new(
                        t_main("mainPerformance.memory.helperNoReport", None),
                        None,
                    )
                    .into()),
                };
            }
            if Instant::now() >= deadline {
                return Err(HelperMemoryBusyError::new(
                    t_main("mainPerformance.memory.timeout", None),
                    None,
                )
                .into());
            }
        }
    }

    fn close(&self) {
        // The request in flight fails with "client closed" and drops its connection; an idle one goes with it.
        self.inner.closed.cancel();
        if let Ok(mut slot) = self.inner.conn.try_lock() {
            *slot = None;
        }
    }
}

/// PORT-NOTE: fails when `deps.sid` is not a user SID and no `pipe_path` is given (TS threw the same error from
/// helperPipePath here).
pub fn create_helper_client(deps: HelperClientDeps) -> anyhow::Result<Arc<dyn HelperClient>> {
    let path = match deps.pipe_path {
        Some(path) => path,
        None => helper_pipe_path(&deps.sid)?,
    };
    let connect: HelperConnect = deps
        .connect
        .unwrap_or_else(|| Arc::new(|path: String| net_connect(path).boxed()));
    Ok(Arc::new(PipeHelperClient {
        inner: Arc::new(PipeInner {
            path,
            connect,
            connect_wait: Duration::from_millis(deps.connect_wait_ms.unwrap_or(3_000)),
            request_timeout: Duration::from_millis(deps.request_timeout_ms.unwrap_or(15_000)),
            retry: Duration::from_millis(deps.retry_ms.unwrap_or(500)),
            log: deps.log,
            conn: Arc::new(tokio::sync::Mutex::new(None)),
            closed: CancellationToken::new(),
        }),
        memory_poll: Duration::from_millis(deps.memory_poll_ms.unwrap_or(500)),
        memory_timeout: Duration::from_millis(deps.memory_timeout_ms.unwrap_or(45_000)),
    }))
}
