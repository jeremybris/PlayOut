// Host launch hand-off between Sunshine and PlayOut (docs: streaming DESIGN.md module 4).
//
// Sunshine's single app runs `"<PlayOut exe>" --stream-launch`. That process (the client below) never opens a
// window or takes the single-instance lock: it connects to a per-user named pipe served by the running PlayOut,
// asks it to run the game armed by `POST /v1/stream/prepare`, and blocks until PlayOut reports the game ended.
// Sunshine sees one long-lived process per stream, so it keeps streaming while the game runs and ends the stream
// when the game exits; when the viewer quits, Sunshine kills the client, the pipe closes, and PlayOut closes the game.
//
// Off Windows (the tests there) the "pipe" is a Unix domain socket at that path, as in Node.

use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::types::{PlayOutEvent, PlayOutEventName};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::events::EventBus;
use crate::host::host;
use crate::launcher::launcher::{spawn_process, SpawnError, SpawnOptions, SpawnStdio};
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;
use crate::main_process::{catch_panic, catch_panic_async, spawn_awaited};

pub const STREAM_LAUNCH_FLAG: &str = "--stream-launch";

/// One request line is tiny; anything longer is not a PlayOut client.
const MAX_LINE_BYTES: usize = 4096;
const REQUEST_TIMEOUT_MS: u64 = 10_000;
pub const CLIENT_CONNECT_TIMEOUT_MS: u64 = 30_000;
const CLIENT_RETRY_MS: u64 = 500;
/// The pause before the pipe server tries again after it could not accept a client.
const ACCEPT_RETRY_MS: u64 = 500;

/// `StreamLaunchRequest.op`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamLaunchOp {
    Run,
}

impl StreamLaunchOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            StreamLaunchOp::Run => "run",
        }
    }
}

impl std::str::FromStr for StreamLaunchOp {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "run" => Ok(StreamLaunchOp::Run),
            other => Err(anyhow!("unknown StreamLaunchOp: {other}")),
        }
    }
}

/// What the client sends: one JSON line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamLaunchRequest {
    pub op: StreamLaunchOp,
    pub token: String,
}

/// What PlayOut answers: one JSON line each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum StreamLaunchEvent {
    #[serde(rename_all = "camelCase")]
    Started {
        game_id: String,
    },
    Ended,
    Error {
        message: String,
    },
}

/// True when PlayOut was started as Sunshine's app command (the blocking client, not the app).
pub fn has_stream_launch_flag<S: AsRef<str>>(argv: &[S]) -> bool {
    argv.iter().any(|a| {
        a.as_ref()
            .strip_prefix(STREAM_LAUNCH_FLAG)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    })
}

/// `\\.\pipe\playout-stream-<hash>`: one pipe per Windows account, so two users signed in on one PC (fast user
/// switching) each reach their own PlayOut. Sunshine runs the app command as the console user, which is the
/// same account as the PlayOut that serves the pipe. The hash keeps the user name out of the pipe namespace.
///
/// `user`: `DOMAIN\name`; `None` is the current user.
pub fn stream_launch_pipe_name(user: Option<&str>) -> String {
    let user = user.map_or_else(current_user_key, str::to_string);
    let mut hash = hex::encode(Sha256::digest(user.to_lowercase().as_bytes()));
    hash.truncate(16);
    format!("\\\\.\\pipe\\playout-stream-{hash}")
}

fn current_user_key() -> String {
    // No account name: the environment is good enough.
    let name = os_user_name().unwrap_or_else(|| std::env::var("USERNAME").unwrap_or_default());
    format!(
        "{}\\{name}",
        std::env::var("USERDOMAIN").unwrap_or_default()
    )
}

/// Node's `os.userInfo().username`: the account this process runs as, whatever the environment says.
#[cfg(windows)]
fn os_user_name() -> Option<String> {
    #[link(name = "advapi32")]
    extern "system" {
        fn GetUserNameW(buffer: *mut u16, size: *mut u32) -> i32;
    }
    // UNLEN + 1.
    let mut buffer = [0u16; 257];
    let mut size = buffer.len() as u32;
    // SAFETY: `size` is the length of `buffer` in characters; the call writes at most that many, and sets `size` to
    // the number written, the closing NUL included.
    if unsafe { GetUserNameW(buffer.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    let length = (size as usize).saturating_sub(1).min(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..length]))
}

/// Node's `os.userInfo().username`: the account this process runs as, whatever the environment says.
#[cfg(unix)]
fn os_user_name() -> Option<String> {
    let mut buffer: Vec<libc::c_char> = vec![0; 16 * 1024];
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call and `buffer.len()` is the buffer's size. `found` is only set when
    // `entry` was filled in, and `pw_name` then points at a NUL-terminated string inside `buffer`.
    unsafe {
        let status = libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        );
        if status != 0 || found.is_null() || (*found).pw_name.is_null() {
            return None;
        }
        Some(
            std::ffi::CStr::from_ptr((*found).pw_name)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// JavaScript's `trim()`, which also takes a byte order mark, and leaves U+0085 alone.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// What a panic said (TS: `err.message` of something thrown).
fn panic_text(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("unknown error")
}

/// The file's text without the white space around it.
async fn read_token(file: &Path) -> std::io::Result<String> {
    let bytes = tokio::fs::read(file).await?;
    Ok(js_trim(&String::from_utf8_lossy(&bytes)).to_string())
}

/// The shared secret of the pipe, created once in `file` (userData). The pipe's default ACL already limits it to
/// this account, but any program of the user could otherwise ask PlayOut to start games; the client reads the
/// token from the same file, so only something that can read PlayOut's data folder can use it.
pub async fn ensure_stream_launch_token(file: impl AsRef<Path>) -> anyhow::Result<String> {
    let file = file.as_ref();
    // Missing: created below.
    if let Ok(existing) = read_token(file).await {
        let valid = existing.len() == 64
            && existing
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if valid {
            return Ok(existing);
        }
    }
    let token = hex::encode(rand::random::<[u8; 32]>());
    if let Some(dir) = file.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut out = options.open(file).await?;
    out.write_all(token.as_bytes()).await?;
    out.flush().await?;
    Ok(token)
}

/// Compared in constant time, over the hashes (which also makes the lengths equal).
fn token_equals(a: &str, b: &str) -> bool {
    let x = Sha256::digest(a.as_bytes());
    let y = Sha256::digest(b.as_bytes());
    let difference = x
        .iter()
        .zip(y.iter())
        .fold(0u8, |acc, (p, q)| acc | (p ^ q));
    std::hint::black_box(difference) == 0
}

// ---------------------------------------------------------------------------
// The pipe itself
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod pipe {
    use std::io;
    use std::time::Duration;

    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use tokio::time::Instant;

    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_INVALID_NAME: i32 = 123;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_PIPE_BUSY: i32 = 231;
    /// How long a client waits for a free instance of the pipe, and how often it looks (libuv: WaitNamedPipe, 30 s).
    const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
    const BUSY_RETRY: Duration = Duration::from_millis(20);

    pub type ServerStream = NamedPipeServer;
    pub type ClientStream = NamedPipeClient;

    /// The listening end: always holds one instance no client has yet.
    pub struct Listener {
        name: String,
        pending: Option<NamedPipeServer>,
    }

    impl Listener {
        pub fn bind(name: &str) -> anyhow::Result<Self> {
            // The first instance only: a second PlayOut (or another program) serving this name is an error.
            let first = ServerOptions::new()
                .first_pipe_instance(true)
                .create(name)
                .map_err(|err| match err.raw_os_error() {
                    // As Node words them.
                    Some(ERROR_ACCESS_DENIED) => {
                        anyhow::anyhow!("listen EADDRINUSE: address already in use {name}")
                    }
                    Some(ERROR_PATH_NOT_FOUND | ERROR_INVALID_NAME) => {
                        anyhow::anyhow!("listen EACCES: permission denied {name}")
                    }
                    _ => anyhow::anyhow!("listen {name}: {err}"),
                })?;
            Ok(Listener {
                name: name.to_string(),
                pending: Some(first),
            })
        }

        /// The next client. Not to be cancelled unless the listener goes away with it.
        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            let server = match self.pending.take() {
                Some(server) => server,
                None => ServerOptions::new().create(&self.name)?,
            };
            server.connect().await?;
            // The next instance, before this one can close: the name must not disappear in between. A failure is
            // reported by the next call, which tries again.
            self.pending = ServerOptions::new().create(&self.name).ok();
            Ok(server)
        }
    }

    pub async fn open(name: &str) -> io::Result<ClientStream> {
        let deadline = Instant::now() + BUSY_TIMEOUT;
        loop {
            match ClientOptions::new().open(name) {
                // The server is between two instances: it is there.
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY) && Instant::now() < deadline =>
                {
                    tokio::time::sleep(BUSY_RETRY).await
                }
                result => return result,
            }
        }
    }
}

#[cfg(unix)]
mod pipe {
    use std::io;
    use std::path::PathBuf;

    use tokio::net::{UnixListener, UnixStream};

    pub type ServerStream = UnixStream;
    pub type ClientStream = UnixStream;

    /// The listening end; its socket file goes away with it.
    pub struct Listener {
        path: PathBuf,
        listener: UnixListener,
    }

    impl Listener {
        pub fn bind(name: &str) -> anyhow::Result<Self> {
            let listener = UnixListener::bind(name).map_err(|err| match err.kind() {
                // As Node words them.
                io::ErrorKind::AddrInUse => {
                    anyhow::anyhow!("listen EADDRINUSE: address already in use {name}")
                }
                io::ErrorKind::PermissionDenied => {
                    anyhow::anyhow!("listen EACCES: permission denied {name}")
                }
                _ => anyhow::anyhow!("listen {name}: {err}"),
            })?;
            Ok(Listener {
                path: PathBuf::from(name),
                listener,
            })
        }

        /// The next client.
        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            let (stream, _) = self.listener.accept().await?;
            Ok(stream)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub async fn open(name: &str) -> io::Result<ClientStream> {
        UnixStream::connect(name).await
    }
}

/// Windows reports the other end's leaving as a broken pipe: the end of the stream, not an error.
fn is_end_of_pipe(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::BrokenPipe
}

// ---------------------------------------------------------------------------
// Server (PlayOut main)
// ---------------------------------------------------------------------------

/// What starting the armed game gave (TS: `{ gameId } | { error }`; a rejected `onRun` was treated as `{ error }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamLaunchRunResult {
    Started { game_id: String },
    Error { error: String },
}

/// `StreamLaunchServerDeps.onRun`.
pub type OnRunFn = Arc<dyn Fn() -> BoxFuture<'static, StreamLaunchRunResult> + Send + Sync>;
/// `StreamLaunchServerDeps.waitEnded`.
pub type WaitEndedFn =
    Arc<dyn Fn(&str, CancellationToken) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;
/// `StreamLaunchServerDeps.onClientGone`.
pub type OnClientGoneFn = Arc<dyn Fn(&str) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

#[derive(Clone)]
pub struct StreamLaunchServerDeps {
    pub pipe_name: String,
    pub token: String,
    /// Start the armed game. Resolve with an error message when nothing is armed or the launch failed.
    pub on_run: OnRunFn,
    /// Resolve when the started game's session ended. The token is cancelled when the client went away first; the
    /// future may then stay pending (the server no longer waits for it, but lets it run on so it can clean up). See
    /// [`session_end_waiter`].
    pub wait_ended: WaitEndedFn,
    /// The client closed the pipe while the game ran: the viewer left the stream, so the game should close.
    pub on_client_gone: OnClientGoneFn,
    pub log: Logger,
    pub request_timeout_ms: Option<u64>,
}

#[async_trait]
pub trait StreamLaunchServer: Send + Sync {
    async fn listen(&self) -> anyhow::Result<()>;
    /// Stop listening and drop connected clients without closing their games (PlayOut is quitting).
    async fn close(&self);
    /// The game a connected client is running, or None.
    fn active(&self) -> Option<String>;
    /// Drop the connected client as if it had closed the pipe itself: its game is closed (`on_client_gone`) and the
    /// slot freed. For a stream that ended without the client going away (Sunshine died and left its app running).
    fn drop_client(&self);
}

enum Outgoing {
    Message(StreamLaunchEvent),
    /// Close the pipe once everything before it is written.
    End,
}

/// One connected client, as the rest of the server sees it. The pipe itself belongs to the task in [`connection`].
#[derive(Clone)]
struct Socket {
    outgoing: mpsc::UnboundedSender<Outgoing>,
    /// Cancelled when the pipe closed, and to close it at once (`socket.destroy()`).
    closed: CancellationToken,
}

impl Socket {
    fn send(&self, message: StreamLaunchEvent) {
        if !self.closed.is_cancelled() {
            let _ = self.outgoing.send(Outgoing::Message(message));
        }
    }

    fn end(&self) {
        let _ = self.outgoing.send(Outgoing::End);
    }

    fn fail(&self, message: impl Into<String>) {
        self.send(StreamLaunchEvent::Error {
            message: message.into(),
        });
        self.end();
    }

    fn destroy(&self) {
        self.closed.cancel();
    }
}

struct Slot {
    id: u64,
    socket: Socket,
    game_id: Option<String>,
}

/// The pipe while it is served.
struct Listening {
    /// Stops the accept loop and closes every client's pipe.
    stop: CancellationToken,
    /// The accept loop and one task per connected client.
    tasks: TaskTracker,
}

struct ServerInner {
    deps: StreamLaunchServerDeps,
    listening: Mutex<Option<Listening>>,
    closing: AtomicBool,
    next_slot: AtomicU64,
    /// One stream at a time: Sunshine has one app and one viewer.
    busy: Mutex<Option<Slot>>,
}

/// Frees the stream slot when the client that took it is completely done.
struct SlotGuard {
    inner: Arc<ServerInner>,
    id: u64,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut busy = self.inner.busy.lock();
        if busy.as_ref().is_some_and(|slot| slot.id == self.id) {
            *busy = None;
        }
    }
}

impl ServerInner {
    fn run(self: &Arc<Self>, socket: &Socket) {
        let slot = {
            let mut busy = self.busy.lock();
            // `close` got here first: it frees the slot under this lock, and nothing may take it afterwards.
            if socket.closed.is_cancelled() {
                return;
            }
            if busy.is_some() {
                None
            } else {
                let id = self.next_slot.fetch_add(1, Ordering::Relaxed);
                *busy = Some(Slot {
                    id,
                    socket: socket.clone(),
                    game_id: None,
                });
                Some(SlotGuard {
                    inner: Arc::clone(self),
                    id,
                })
            }
        };
        let Some(slot) = slot else {
            self.deps
                .log
                .warn("stream launch refused: another stream is running a game");
            socket.fail("busy");
            return;
        };
        // The slot is held until `serve` is completely done, including closing the game of a client that left.
        // Releasing it when the pipe closes would let a quick reconnect run a second launch beside a pending
        // one, or be told 'started' for a game that the first client's stop is about to kill.
        let socket = socket.clone();
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            let served = catch_panic_async(inner.serve(&socket, slot.id)).await;
            drop(slot);
            // Without an answer the client, and with it Sunshine's stream, would wait forever.
            if let Err(panic) = served {
                let message = panic_text(&*panic);
                inner
                    .deps
                    .log
                    .error(format!("stream launch failed: {message}"));
                socket.fail(message);
            }
        });
    }

    /// The viewer left while the game started or ran: close it, unless PlayOut itself is quitting.
    async fn close_game(&self, game_id: &str) {
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        let log = &self.deps.log;
        log.info(format!(
            "stream launch client left while {game_id} runs; closing the game"
        ));
        if let Err(err) = (self.deps.on_client_gone)(game_id).await {
            log.warn(format!("closing {game_id} failed: {err}"));
        }
    }

    async fn serve(&self, socket: &Socket, slot_id: u64) {
        let log = &self.deps.log;
        let left = || socket.closed.is_cancelled();

        let game_id = match (self.deps.on_run)().await {
            StreamLaunchRunResult::Started { game_id } => game_id,
            StreamLaunchRunResult::Error { error } => {
                log.warn(format!("stream launch failed: {error}"));
                socket.fail(error);
                return;
            }
        };
        if let Some(slot) = self.busy.lock().as_mut().filter(|slot| slot.id == slot_id) {
            slot.game_id = Some(game_id.clone());
        }
        if left() {
            // Gone during the launch (the viewer gave up while the game started): close it like any other leave.
            self.close_game(&game_id).await;
            return;
        }
        log.info(format!("stream launch started {game_id}"));
        socket.send(StreamLaunchEvent::Started {
            game_id: game_id.clone(),
        });
        // A task of its own: when the client leaves, the server stops waiting for it but it still runs to its end
        // (a promise did too), which is where the streaming service clears its state.
        let ended = spawn_awaited((self.deps.wait_ended)(
            &game_id,
            socket.closed.child_token(),
        ));
        let result = tokio::select! {
            biased;
            _ = socket.closed.cancelled() => Ok(()),
            result = ended => result.unwrap_or_else(|err| Err(anyhow!("{err}"))),
        };
        if left() {
            self.close_game(&game_id).await;
            return;
        }
        if let Err(err) = result {
            socket.fail(err.to_string());
            return;
        }
        log.info(format!("stream launch: {game_id} ended"));
        socket.send(StreamLaunchEvent::Ended);
        socket.end();
    }

    /// The first line of a client.
    fn on_request(self: &Arc<Self>, socket: &Socket, line: &[u8]) {
        // Decoded as Node's 'utf8' does: a bad byte becomes U+FFFD. Anything that is not a JSON object has no `op`.
        let request: Value =
            serde_json::from_str(&String::from_utf8_lossy(line)).unwrap_or(Value::Null);
        if request.get("op").and_then(Value::as_str) != Some(StreamLaunchOp::Run.as_str()) {
            socket.fail("unknown request");
            return;
        }
        let authorized = request
            .get("token")
            .and_then(Value::as_str)
            .is_some_and(|token| token_equals(token, &self.deps.token));
        if !authorized {
            self.deps.log.warn("stream launch refused: wrong token");
            socket.fail("unauthorized");
            return;
        }
        self.run(socket);
    }
}

/// Owns one client's pipe: reads its request, writes the answers, and notices when either side closes it.
async fn connection<S>(inner: Arc<ServerInner>, stream: S, closed: CancellationToken)
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    // Declared before the pipe's halves, so it goes last: `closed` is cancelled once the pipe is closed.
    let _closed = closed.clone().drop_guard();
    let log = &inner.deps.log;
    let (outgoing, mut messages) = mpsc::unbounded_channel();
    let socket = Socket {
        outgoing,
        closed: closed.clone(),
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    let deadline = Instant::now()
        + Duration::from_millis(inner.deps.request_timeout_ms.unwrap_or(REQUEST_TIMEOUT_MS));
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut handled = false;
    loop {
        tokio::select! {
            biased;
            _ = closed.cancelled() => break,
            _ = tokio::time::sleep_until(deadline), if !handled => break,
            message = messages.recv() => match message {
                Some(Outgoing::Message(message)) => {
                    // Plain strings: this cannot fail.
                    let Ok(mut line) = serde_json::to_vec(&message) else { continue };
                    line.push(b'\n');
                    let written = tokio::select! {
                        biased;
                        _ = closed.cancelled() => break,
                        written = writer.write_all(&line) => written,
                    };
                    if let Err(err) = written {
                        log.debug(format!("stream launch pipe error: {err}"));
                        break;
                    }
                }
                Some(Outgoing::End) | None => {
                    let _ = writer.shutdown().await;
                    break;
                }
            },
            // Read on after the request too: that is how the client's leaving is noticed.
            read = reader.read(&mut chunk) => match read {
                Ok(0) => break,
                Err(err) => {
                    if !is_end_of_pipe(&err) {
                        log.debug(format!("stream launch pipe error: {err}"));
                    }
                    break;
                }
                Ok(_) if handled => {}
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    match buffer.iter().position(|b| *b == b'\n') {
                        Some(nl) => {
                            handled = true;
                            inner.on_request(&socket, &buffer[..nl]);
                            buffer = Vec::new();
                        }
                        // PORT-NOTE: bytes, as the constant says; the original counted UTF-16 units.
                        None if buffer.len() > MAX_LINE_BYTES => break,
                        None => {}
                    }
                }
            },
        }
    }
}

/// The accept loop: one task per client until `stop`.
async fn accept_clients(
    inner: Arc<ServerInner>,
    mut listener: pipe::Listener,
    stop: CancellationToken,
    tasks: TaskTracker,
) {
    loop {
        let accepted: std::io::Result<pipe::ServerStream> = tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok(stream) => {
                tasks.spawn(connection(Arc::clone(&inner), stream, stop.child_token()));
            }
            Err(err) => {
                inner
                    .deps
                    .log
                    .warn(format!("stream launch pipe server error: {err}"));
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_millis(ACCEPT_RETRY_MS)) => {}
                }
            }
        }
    }
}

struct PipeStreamLaunchServer {
    inner: Arc<ServerInner>,
}

#[async_trait]
impl StreamLaunchServer for PipeStreamLaunchServer {
    async fn listen(&self) -> anyhow::Result<()> {
        let inner = &self.inner;
        inner.closing.store(false, Ordering::SeqCst);
        let listener = pipe::Listener::bind(&inner.deps.pipe_name)?;
        let stop = CancellationToken::new();
        let tasks = TaskTracker::new();
        tasks.spawn(accept_clients(
            Arc::clone(inner),
            listener,
            stop.clone(),
            tasks.clone(),
        ));
        *inner.listening.lock() = Some(Listening { stop, tasks });
        inner.deps.log.info(format!(
            "stream launch pipe listening on {}",
            inner.deps.pipe_name
        ));
        Ok(())
    }

    async fn close(&self) {
        let inner = &self.inner;
        let listening = {
            let mut busy = inner.busy.lock();
            // Before the clients are dropped: their games stay open.
            inner.closing.store(true, Ordering::SeqCst);
            let listening = inner.listening.lock().take();
            if let Some(listening) = &listening {
                listening.stop.cancel();
            }
            busy.take();
            listening
        };
        if let Some(listening) = listening {
            listening.tasks.close();
            listening.tasks.wait().await;
        }
    }

    fn active(&self) -> Option<String> {
        self.inner
            .busy
            .lock()
            .as_ref()
            .and_then(|slot| slot.game_id.clone())
    }

    fn drop_client(&self) {
        // Closing the pipe ends the wait in `serve`, which then closes the game and frees the slot.
        let socket = self
            .inner
            .busy
            .lock()
            .as_ref()
            .map(|slot| slot.socket.clone());
        if let Some(socket) = socket {
            socket.destroy();
        }
    }
}

pub fn create_stream_launch_server(deps: StreamLaunchServerDeps) -> Arc<dyn StreamLaunchServer> {
    Arc::new(PipeStreamLaunchServer {
        inner: Arc::new(ServerInner {
            deps,
            listening: Mutex::new(None),
            closing: AtomicBool::new(false),
            next_slot: AtomicU64::new(1),
            busy: Mutex::new(None),
        }),
    })
}

/// What [`session_end_waiter`] needs from the launcher and the event bus.
#[derive(Clone)]
pub struct SessionEndSources {
    pub events: EventBus,
    /// The id of the game of `LauncherService::running`.
    pub running: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

/// Event subscriptions that end when this is dropped.
struct Subscriptions(Vec<Unsubscribe>);

impl Drop for Subscriptions {
    fn drop(&mut self) {
        for off in self.0.drain(..) {
            off();
        }
    }
}

/// `wait_ended` for the server from the session events: resolves when the game's session ends, or when another
/// game's session replaces it (someone at the host started something else). A game PlayOut cannot track
/// (tracking 'none', the session already over) never resolves: the stream then lasts until the viewer quits,
/// which is Sunshine's behaviour for a detached app.
///
/// The events are listened to from the call on, not from the first poll of the future it returns.
pub fn session_end_waiter(sources: SessionEndSources) -> WaitEndedFn {
    Arc::new(move |game_id: &str, signal: CancellationToken| {
        if signal.is_cancelled() {
            return futures::future::ready(Ok(())).boxed();
        }
        let done = CancellationToken::new();
        let mut subscriptions = Subscriptions(Vec::new());
        if (sources.running)().as_deref() == Some(game_id) {
            let (id, ended) = (game_id.to_string(), done.clone());
            subscriptions.0.push(
                sources
                    .events
                    .on(PlayOutEventName::SessionEnded, move |event| {
                        if matches!(event, PlayOutEvent::SessionEnded(p) if p.game_id == id) {
                            ended.cancel();
                        }
                    }),
            );
            let (id, replaced) = (game_id.to_string(), done.clone());
            subscriptions.0.push(sources.events.on(
                PlayOutEventName::SessionStarted,
                move |event| {
                    if matches!(event, PlayOutEvent::SessionStarted(p) if p.game_id != id) {
                        replaced.cancel();
                    }
                },
            ));
        }
        async move {
            let _subscriptions = subscriptions;
            tokio::select! {
                _ = signal.cancelled() => {}
                _ = done.cancelled() => {}
            }
            Ok(())
        }
        .boxed()
    })
}

// ---------------------------------------------------------------------------
// Client (`PlayOut.exe --stream-launch`, run by Sunshine)
// ---------------------------------------------------------------------------

/// `StreamLaunchClientOptions.log`.
pub type ClientLogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// `StreamLaunchClientOptions.sleep`: milliseconds.
pub type ClientSleepFn = Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone, Default)]
pub struct StreamLaunchClientOptions {
    pub pipe_name: String,
    pub token_file: PathBuf,
    /// How long to keep trying to reach PlayOut (it may be starting). Default 30 s.
    pub connect_timeout_ms: Option<u64>,
    pub retry_ms: Option<u64>,
    /// Start PlayOut when the pipe is not there; default: the PlayOut exe (portable-aware), detached.
    pub start_app: Option<Arc<dyn Fn() + Send + Sync>>,
    pub log: Option<ClientLogFn>,
    pub sleep: Option<ClientSleepFn>,
}

/// The blocking client. Resolves with the process exit code: 0 when the game ended normally, 1 on an error
/// (PlayOut unreachable, nothing armed, launch failed, PlayOut went away), 2 without the flag. Never fails.
pub async fn run_stream_launch_client<S: AsRef<str>>(
    argv: &[S],
    options: StreamLaunchClientOptions,
) -> i32 {
    if !has_stream_launch_flag(argv) {
        return 2;
    }
    let log = |line: &str| {
        if let Some(log) = &options.log {
            log(line);
        }
    };
    let timeout = options
        .connect_timeout_ms
        .unwrap_or(CLIENT_CONNECT_TIMEOUT_MS);
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let mut app_started = false;
    loop {
        let err = match reach_play_out(&options).await {
            Ok((stream, token)) => return converse(stream, &token, &log).await,
            Err(err) => err,
        };
        if !app_started {
            app_started = true;
            log(&format!("PlayOut is not reachable ({err}); starting it"));
            let started = catch_panic(|| match &options.start_app {
                Some(start_app) => start_app(),
                None => start_play_out(None),
            });
            if let Err(panic) = started {
                log(&format!("could not start PlayOut: {}", panic_text(&*panic)));
            }
        }
        if Instant::now() >= deadline {
            log("PlayOut did not answer in time");
            return 1;
        }
        let retry_ms = options.retry_ms.unwrap_or(CLIENT_RETRY_MS);
        match &options.sleep {
            Some(sleep) => sleep(retry_ms).await,
            None => tokio::time::sleep(Duration::from_millis(retry_ms)).await,
        }
    }
}

/// The connected pipe and the token to show it.
async fn reach_play_out(
    options: &StreamLaunchClientOptions,
) -> std::io::Result<(pipe::ClientStream, String)> {
    // Read on every try: a first run of PlayOut creates the file only once streaming starts.
    let token = read_token(&options.token_file).await?;
    let stream = open_pipe(&options.pipe_name).await?;
    Ok((stream, token))
}

pub(super) async fn open_pipe(pipe_name: &str) -> std::io::Result<pipe::ClientStream> {
    pipe::open(pipe_name).await
}

/// JavaScript's `String(message[key])`, for the log.
fn field_text(message: &Value, key: &str) -> String {
    match message.get(key) {
        None => "undefined".to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

async fn converse<S>(mut stream: S, token: &str, log: &(impl Fn(&str) + Sync)) -> i32
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = StreamLaunchRequest {
        op: StreamLaunchOp::Run,
        token: token.to_string(),
    };
    let mut line = serde_json::to_vec(&request).unwrap_or_default();
    line.push(b'\n');
    if let Err(err) = stream.write_all(&line).await {
        log(&format!("pipe error: {err}"));
        log("PlayOut closed the connection before the game ended");
        return 1;
    }
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(n) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            end => {
                if let Err(err) = end {
                    if !is_end_of_pipe(&err) {
                        log(&format!("pipe error: {err}"));
                    }
                }
                log("PlayOut closed the connection before the game ended");
                return 1;
            }
        }
        while let Some(nl) = buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=nl).collect();
            let Ok(message) = serde_json::from_slice::<Value>(&line[..nl]) else {
                continue;
            };
            match message.get("event").and_then(Value::as_str) {
                Some("started") => log(&format!("started {}", field_text(&message, "gameId"))),
                Some("ended") => return 0,
                Some("error") => {
                    log(&format!(
                        "PlayOut refused: {}",
                        field_text(&message, "message")
                    ));
                    return 1;
                }
                _ => {}
            }
        }
    }
}

/// How [`start_play_out`] starts a process (TS: `typeof spawn`).
pub type SpawnFn =
    dyn Fn(&str, &[String], &SpawnOptions) -> Result<ChildProcess, SpawnError> + Send + Sync;

/// Start the installed or portable PlayOut exe (a portable build runs from a temp copy of itself) through
/// Explorer. This client runs inside the job object Sunshine gives its app and terminates when the stream ends;
/// a detached child stays in that job (nothing asks for breakaway), so PlayOut started directly would
/// die with the stream. Explorer is outside the job, and the PlayOut it starts is an ordinary app of the user.
///
/// `spawn_fn`: `None` starts a real process (inside a tokio runtime).
pub fn start_play_out(spawn_fn: Option<&SpawnFn>) {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let exe = env("PORTABLE_EXECUTABLE_FILE")
        .unwrap_or_else(|| host().exe_path().to_string_lossy().into_owned());
    // By full path: a bare name is looked up in the current folder (here the PlayOut exe's) before PATH.
    let windows = env("SystemRoot")
        .or_else(|| env("windir"))
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let explorer = Path::new(&windows).join("explorer.exe");
    let options = SpawnOptions {
        detached: true,
        stdio: SpawnStdio::Ignore,
        ..Default::default()
    };
    // A failure stays silent (the client says so itself when PlayOut never answers), and the child is not waited for.
    let _ = spawn_fn.unwrap_or(&spawn_process)(&explorer.to_string_lossy(), &[exe], &options);
}
