//! PlayOut's end of the in-game overlay's pipe (ingame-helper/PROTOCOL.md, section 2): a named-pipe server with a
//! random name and token, made for one injection. It takes one client, which must open with a HELLO carrying the
//! token, the protocol version and the game's pid; anything else is dropped. Once the DLL is in, the server stops
//! listening, PINGs it every 500 ms and counts it gone when no PONG came for 2 s.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use parking_lot::Mutex;
use rand::RngCore;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::protocol::{
    encode_json, parse_hello, parse_json_payload, FaultPayload, FromDll, HelloPayload, LogLevel,
    LogPayload, MessageReader, PresentingPayload, ResizePayload, ToDll, UnsupportedPayload,
    PIPE_PREFIX, PROTOCOL_VERSION,
};
use crate::host::Unsubscribe;
use crate::logger::Logger;

pub const PING_MS: u64 = 500;
pub const PONG_TIMEOUT_MS: u64 = 2_000;
/// A client that sends no HELLO this long after connecting is dropped.
pub const HELLO_TIMEOUT_MS: u64 = 5_000;
/// Frames are dropped (the next one is sent whole) while this much is still waiting to be written.
pub const FRAME_BACKLOG_BYTES: usize = 48 * 1024 * 1024;

/// What the pipe server reports, with its payload (the TS `PipeServerEvents` map, one variant per entry).
#[derive(Debug, Clone, PartialEq)]
pub enum PipeServerEvents {
    Hello(HelloPayload),
    Resize(ResizePayload),
    Presenting(PresentingPayload),
    Unsupported(UnsupportedPayload),
    Fault(FaultPayload),
    Hidden,
    Log(LogPayload),
    /// The DLL is gone: the pipe closed, it missed the heartbeat or broke the protocol (the reason says which).
    Gone {
        reason: String,
    },
}

impl PipeServerEvents {
    /// Which event this is.
    pub fn event(&self) -> PipeServerEvent {
        match self {
            PipeServerEvents::Hello(_) => PipeServerEvent::Hello,
            PipeServerEvents::Resize(_) => PipeServerEvent::Resize,
            PipeServerEvents::Presenting(_) => PipeServerEvent::Presenting,
            PipeServerEvents::Unsupported(_) => PipeServerEvent::Unsupported,
            PipeServerEvents::Fault(_) => PipeServerEvent::Fault,
            PipeServerEvents::Hidden => PipeServerEvent::Hidden,
            PipeServerEvents::Log(_) => PipeServerEvent::Log,
            PipeServerEvents::Gone { .. } => PipeServerEvent::Gone,
        }
    }
}

/// The name of an event (`keyof PipeServerEvents`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PipeServerEvent {
    Hello,
    Resize,
    Presenting,
    Unsupported,
    Fault,
    Hidden,
    Log,
    Gone,
}

impl PipeServerEvent {
    pub const fn as_str(&self) -> &'static str {
        match self {
            PipeServerEvent::Hello => "hello",
            PipeServerEvent::Resize => "resize",
            PipeServerEvent::Presenting => "presenting",
            PipeServerEvent::Unsupported => "unsupported",
            PipeServerEvent::Fault => "fault",
            PipeServerEvent::Hidden => "hidden",
            PipeServerEvent::Log => "log",
            PipeServerEvent::Gone => "gone",
        }
    }
}

impl std::str::FromStr for PipeServerEvent {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "hello" => Ok(PipeServerEvent::Hello),
            "resize" => Ok(PipeServerEvent::Resize),
            "presenting" => Ok(PipeServerEvent::Presenting),
            "unsupported" => Ok(PipeServerEvent::Unsupported),
            "fault" => Ok(PipeServerEvent::Fault),
            "hidden" => Ok(PipeServerEvent::Hidden),
            "log" => Ok(PipeServerEvent::Log),
            "gone" => Ok(PipeServerEvent::Gone),
            _ => Err(anyhow::anyhow!("unknown pipe server event '{s}'")),
        }
    }
}

impl std::fmt::Display for PipeServerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A listener of one event: it gets that event's variant of [`PipeServerEvents`].
pub type PipeServerListener = Arc<dyn Fn(&PipeServerEvents) + Send + Sync>;

#[async_trait]
pub trait PipeServer: Send + Sync {
    /// `\\.\pipe\PlayOut-ingame-<32 hex>`.
    fn name(&self) -> String;
    /// 64 hex characters, passed to the DLL through the config mapping.
    fn token(&self) -> String;
    async fn listen(&self) -> anyhow::Result<()>;
    /// A HELLO was accepted and the pipe has not closed since.
    fn connected(&self) -> bool;
    /// The accepted HELLO (`None` before).
    fn hello(&self) -> Option<HelloPayload>;
    /// Send a control message; false when no DLL is connected.
    fn send(&self, r#type: u32, json: Option<&Value>) -> bool;
    /// Send an encoded FRAME message; false when it was not written (not connected, or the pipe is backed up).
    /// The message is taken whole: a frame is tens of megabytes at most, and the pipe's writer needs its own.
    fn send_frame(&self, message: Vec<u8>) -> bool;
    fn on(&self, event: PipeServerEvent, listener: PipeServerListener) -> Unsubscribe;
    fn close(&self);
}

/// One end of a connected pipe.
pub trait PipeStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> PipeStream for T {}

/// A pipe that takes clients. Dropping it stops listening (clients already taken stay connected).
#[async_trait]
pub trait PipeListener: Send {
    async fn accept(&mut self) -> std::io::Result<Box<dyn PipeStream>>;
}

/// The part of `net` the server uses (tests may pass a fake).
///
/// PORT-NOTE: Node's `createServer(listener)` + `server.listen(name)` are one call here, and the connections come
/// out of [`PipeListener::accept`] instead of going into a callback.
pub trait PipeNet: Send + Sync {
    fn listen(&self, name: &str) -> std::io::Result<Box<dyn PipeListener>>;
}

/// The system's pipes: a Windows named pipe; elsewhere a Unix socket at that path, as Node made of the name.
pub struct SystemPipeNet;

#[cfg(windows)]
mod system {
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    use super::{async_trait, PipeListener, PipeStream};

    pub(super) struct Listener {
        name: String,
        /// The instance the next client connects to.
        next: Option<NamedPipeServer>,
    }

    pub(super) fn listen(name: &str) -> std::io::Result<Box<dyn PipeListener>> {
        // The first instance of the name, or an error: nobody else may already serve this pipe.
        let first = ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)?;
        Ok(Box::new(Listener {
            name: name.to_string(),
            next: Some(first),
        }))
    }

    #[async_trait]
    impl PipeListener for Listener {
        async fn accept(&mut self) -> std::io::Result<Box<dyn PipeStream>> {
            let server = match self.next.take() {
                Some(server) => server,
                None => ServerOptions::new().create(&self.name)?,
            };
            server.connect().await?;
            // The instance for the client after this one; made again by the next accept if it could not be.
            self.next = ServerOptions::new().create(&self.name).ok();
            Ok(Box::new(server))
        }
    }
}

#[cfg(unix)]
mod system {
    use std::path::PathBuf;

    use tokio::net::UnixListener;

    use super::{async_trait, PipeListener, PipeStream};

    pub(super) struct Listener {
        listener: UnixListener,
        path: PathBuf,
    }

    pub(super) fn listen(name: &str) -> std::io::Result<Box<dyn PipeListener>> {
        Ok(Box::new(Listener {
            listener: UnixListener::bind(name)?,
            path: PathBuf::from(name),
        }))
    }

    #[async_trait]
    impl PipeListener for Listener {
        async fn accept(&mut self) -> std::io::Result<Box<dyn PipeStream>> {
            let (stream, _) = self.listener.accept().await?;
            Ok(Box::new(stream))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // Node unlinked the socket's file when the server closed.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(not(any(windows, unix)))]
mod system {
    use super::PipeListener;

    pub(super) fn listen(_name: &str) -> std::io::Result<Box<dyn PipeListener>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no pipes on this system",
        ))
    }
}

impl PipeNet for SystemPipeNet {
    fn listen(&self, name: &str) -> std::io::Result<Box<dyn PipeListener>> {
        system::listen(name)
    }
}

pub struct PipeServerDeps {
    pub log: Logger,
    /// The game the DLL must say it runs in.
    pub game_pid: i64,
    pub net: Option<Arc<dyn PipeNet>>,
    pub random: Option<Arc<dyn Fn(usize) -> Vec<u8> + Send + Sync>>,
    /// Tests: shorter heartbeat.
    pub ping_ms: Option<u64>,
    pub pong_timeout_ms: Option<u64>,
    pub hello_timeout_ms: Option<u64>,
}

impl PipeServerDeps {
    /// The dependencies with every optional one left out.
    pub fn new(log: Logger, game_pid: i64) -> Self {
        PipeServerDeps {
            log,
            game_pid,
            net: None,
            random: None,
            ping_ms: None,
            pong_timeout_ms: None,
            hello_timeout_ms: None,
        }
    }
}

/// `crypto.timingSafeEqual` on the tokens' bytes: no early exit on the first difference.
fn same_token(a: &str, b: &str) -> bool {
    let (x, y) = (a.as_bytes(), b.as_bytes());
    if x.len() != y.len() {
        return false;
    }
    x.iter().zip(y).fold(0u8, |diff, (p, q)| diff | (p ^ q)) == 0
}

fn num(json: &Map<String, Value>, key: &str) -> i64 {
    json.get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .map(|n| n as i64)
        .unwrap_or(0)
}

/// JS's `text.slice(0, units)`: the first `units` UTF-16 code units.
/// PORT-NOTE: a character cut in half at the limit is left out whole (JS kept half a surrogate pair).
fn slice_utf16(text: &str, units: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for c in text.chars() {
        used += c.len_utf16();
        if used > units {
            break;
        }
        out.push(c);
    }
    out
}

fn random_bytes(bytes: usize) -> Vec<u8> {
    let mut out = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut out);
    out
}

enum WriteOp {
    Data(Vec<u8>),
    /// Write what is waiting, then say the writing is over (`socket.end()`).
    End,
}

/// A client's connection (Node's `Socket`, the parts used).
#[derive(Clone)]
struct Conn {
    id: u64,
    tx: mpsc::UnboundedSender<WriteOp>,
    /// Bytes waiting to be written (`socket.writableLength`).
    queued: Arc<AtomicUsize>,
    /// Cancelled: the connection is destroyed.
    cancel: CancellationToken,
}

impl Conn {
    fn destroy(&self) {
        self.cancel.cancel();
    }

    fn destroyed(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn write(&self, bytes: Vec<u8>) -> bool {
        let len = bytes.len();
        self.queued.fetch_add(len, Ordering::SeqCst);
        if self.tx.send(WriteOp::Data(bytes)).is_err() {
            self.queued.fetch_sub(len, Ordering::SeqCst);
            return false;
        }
        true
    }

    fn end(&self) {
        let _ = self.tx.send(WriteOp::End);
    }
}

type Stopped = Shared<BoxFuture<'static, ()>>;

/// The listening side: cancelled to stop it; `stopped` ends once the pipe takes no more clients.
struct ServerHandle {
    cancel: CancellationToken,
    stopped: Stopped,
}

struct State {
    server: Option<ServerHandle>,
    pending: Option<Conn>,
    client: Option<Conn>,
    accepted: Option<HelloPayload>,
    closed: bool,
    gone_sent: bool,
    ping: Option<CancellationToken>,
    last_pong: Instant,
    /// The runtime the server listens in, for what `close()` (not async) still has to do later.
    runtime: Option<tokio::runtime::Handle>,
}

struct Inner {
    log: Logger,
    game_pid: i64,
    net: Arc<dyn PipeNet>,
    ping_ms: u64,
    pong_timeout_ms: u64,
    hello_timeout_ms: u64,
    name: String,
    token: String,
    listeners: Mutex<HashMap<PipeServerEvent, Vec<(u64, PipeServerListener)>>>,
    next_id: AtomicU64,
    st: Mutex<State>,
}

impl Inner {
    fn emit(&self, payload: PipeServerEvents) {
        let event = payload.event();
        let listeners: Vec<PipeServerListener> = self
            .listeners
            .lock()
            .get(&event)
            .map(|set| set.iter().map(|(_, l)| l.clone()).collect())
            .unwrap_or_default();
        for l in listeners {
            // A listener that fails must not take the pipe down with it.
            if crate::main_process::catch_panic(|| l(&payload)).is_err() {
                self.log
                    .warn(format!("ingame pipe: {event} listener failed"));
            }
        }
    }

    /// Stop listening. The answer ends once the pipe takes no more clients (`None`: it was not listening).
    fn stop_server(&self) -> Option<Stopped> {
        let server = self.st.lock().server.take()?;
        server.cancel.cancel();
        Some(server.stopped)
    }

    fn gone(&self, reason: &str) {
        let (client, emit) = {
            let mut st = self.st.lock();
            if let Some(ping) = st.ping.take() {
                ping.cancel();
            }
            let client = st.client.take();
            let emit = st.accepted.is_some() && !st.gone_sent;
            if emit {
                st.gone_sent = true;
            }
            (client, emit)
        };
        if let Some(c) = client {
            c.destroy();
        }
        if emit {
            self.log.info(format!("ingame pipe: DLL gone ({reason})"));
            self.emit(PipeServerEvents::Gone {
                reason: reason.to_string(),
            });
        }
    }

    fn on_message(&self, r#type: u32, payload: &[u8]) {
        let json = parse_json_payload(payload).unwrap_or_default();
        let text = |key: &str, fallback: &str| {
            json.get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_string()
        };
        let flag = |key: &str| json.get(key) == Some(&Value::Bool(true));
        match r#type {
            FromDll::PONG => self.st.lock().last_pong = Instant::now(),
            FromDll::RESIZE => self.emit(PipeServerEvents::Resize(ResizePayload {
                width: num(&json, "width"),
                height: num(&json, "height"),
                format: num(&json, "format"),
                exclusive: flag("exclusive"),
            })),
            FromDll::PRESENTING => self.emit(PipeServerEvents::Presenting(PresentingPayload {
                held: flag("held"),
            })),
            FromDll::UNSUPPORTED => self.emit(PipeServerEvents::Unsupported(UnsupportedPayload {
                reason: text("reason", "unknown"),
            })),
            FromDll::FAULT => self.emit(PipeServerEvents::Fault(FaultPayload {
                r#where: text("where", "?"),
                code: num(&json, "code"),
            })),
            FromDll::HIDDEN => self.emit(PipeServerEvents::Hidden),
            FromDll::LOG => {
                let level = json
                    .get("level")
                    .and_then(Value::as_str)
                    .and_then(|level| level.parse::<LogLevel>().ok())
                    .unwrap_or(LogLevel::Info);
                let message = json
                    .get("message")
                    .and_then(Value::as_str)
                    .map(|message| slice_utf16(message, 2000))
                    .unwrap_or_default();
                self.emit(PipeServerEvents::Log(LogPayload { level, message }));
            }
            // Only the first message may be a HELLO; a later one is ignored.
            FromDll::HELLO => {}
            other => self
                .log
                .debug(format!("ingame pipe: unknown message {other}")),
        }
    }

    fn reject(&self, conn: &Conn, why: &str) {
        self.log
            .warn(format!("ingame pipe: dropped a client ({why})"));
        {
            let mut st = self.st.lock();
            if st.pending.as_ref().is_some_and(|p| p.id == conn.id) {
                st.pending = None;
            }
        }
        conn.destroy();
    }

    fn is_client(&self, conn: &Conn) -> bool {
        self.st
            .lock()
            .client
            .as_ref()
            .is_some_and(|c| c.id == conn.id)
    }

    fn send(&self, r#type: u32, json: Option<&Value>) -> bool {
        let Some(c) = self.st.lock().client.clone() else {
            return false;
        };
        if c.destroyed() {
            return false;
        }
        match encode_json(r#type, json) {
            Ok(message) => c.write(message),
            Err(_) => false,
        }
    }

    fn on_connection(self: &Arc<Self>, stream: Box<dyn PipeStream>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let conn = Conn {
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            tx,
            queued: Arc::new(AtomicUsize::new(0)),
            cancel: CancellationToken::new(),
        };
        {
            let mut st = self.st.lock();
            if st.closed || st.client.is_some() || st.pending.is_some() {
                // One client at a time: this one is dropped (the stream closes as it goes out of scope).
                return;
            }
            st.pending = Some(conn.clone());
        }
        tokio::spawn(run_connection(self.clone(), stream, conn, rx));
    }

    /// The bytes a client sent. `ok`: its HELLO was accepted.
    async fn on_data(
        self: &Arc<Self>,
        conn: &Conn,
        reader: &mut MessageReader,
        ok: &mut bool,
        chunk: &[u8],
    ) {
        let messages = match reader.push(chunk) {
            Ok(messages) => messages,
            Err(err) => {
                if *ok {
                    self.gone(&format!("protocol error: {err}"));
                } else {
                    self.reject(conn, &err.to_string());
                }
                return;
            }
        };
        for m in messages {
            if !*ok {
                let hello = if m.r#type == FromDll::HELLO {
                    parse_hello(parse_json_payload(&m.payload).as_ref())
                } else {
                    None
                };
                let Some(hello) = hello else {
                    return self.reject(conn, "first message is not a HELLO");
                };
                if !same_token(&hello.token, &self.token) {
                    return self.reject(conn, "wrong token");
                }
                if hello.proto != PROTOCOL_VERSION {
                    return self.reject(conn, &format!("protocol {}", hello.proto));
                }
                if hello.pid != self.game_pid {
                    return self.reject(conn, &format!("pid {}, not {}", hello.pid, self.game_pid));
                }
                *ok = true;
                // PORT-NOTE: TS made the socket the client and then closed the server, at once. Here the pipe
                // stops listening first, and only once it really takes no more clients is the DLL counted as
                // connected: the listener belongs to another task, which has to let go of it. Until then this
                // connection is still the pending one, so nobody else gets in.
                if let Some(stopped) = self.stop_server() {
                    stopped.await;
                }
                let ping = CancellationToken::new();
                {
                    let mut st = self.st.lock();
                    let pending = st.pending.as_ref().is_some_and(|p| p.id == conn.id);
                    if pending {
                        st.pending = None;
                    }
                    if !pending || st.closed || conn.destroyed() {
                        // Closed or dropped while the pipe stopped listening.
                        return;
                    }
                    st.client = Some(conn.clone());
                    st.accepted = Some(hello.clone());
                    st.last_pong = Instant::now();
                    st.ping = Some(ping.clone());
                }
                tokio::spawn(ping_loop(self.clone(), ping));
                self.log.info(format!(
                    "ingame pipe: DLL {} connected ({}, {}x{}, format {}{})",
                    hello.dll,
                    hello.api,
                    hello.width,
                    hello.height,
                    hello.format,
                    if hello.exclusive { ", exclusive" } else { "" }
                ));
                self.emit(PipeServerEvents::Hello(hello));
                continue;
            }
            if !self.is_client(conn) {
                return;
            }
            self.on_message(m.r#type, &m.payload);
        }
    }
}

/// PING every `ping_ms`; the DLL is gone when its last PONG is older than `pong_timeout_ms`.
async fn ping_loop(inner: Arc<Inner>, ping: CancellationToken) {
    loop {
        tokio::select! {
            biased;
            _ = ping.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(inner.ping_ms)) => {}
        }
        if ping.is_cancelled() {
            return;
        }
        let last_pong = inner.st.lock().last_pong;
        if last_pong.elapsed() > Duration::from_millis(inner.pong_timeout_ms) {
            inner.gone("no PONG");
            return;
        }
        inner.send(ToDll::PING, None);
    }
}

/// Writes what the connection is given, in order, until it is destroyed.
async fn write_loop<W: AsyncWrite + Unpin>(
    mut wr: W,
    mut rx: mpsc::UnboundedReceiver<WriteOp>,
    conn: Conn,
) {
    loop {
        let op = tokio::select! {
            biased;
            _ = conn.cancel.cancelled() => break,
            op = rx.recv() => op,
        };
        match op {
            Some(WriteOp::Data(bytes)) => {
                let written = tokio::select! {
                    biased;
                    _ = conn.cancel.cancelled() => break,
                    written = wr.write_all(&bytes) => written,
                };
                conn.queued.fetch_sub(bytes.len(), Ordering::SeqCst);
                if written.is_err() {
                    // A pipe that cannot be written is closed.
                    conn.destroy();
                    break;
                }
            }
            Some(WriteOp::End) => {
                tokio::select! {
                    biased;
                    _ = conn.cancel.cancelled() => {}
                    _ = async {
                        let _ = wr.flush().await;
                        let _ = wr.shutdown().await;
                    } => {}
                }
                // The other end closes the pipe, or the connection is destroyed.
                conn.cancel.cancelled().await;
                break;
            }
            None => break,
        }
    }
}

async fn run_connection(
    inner: Arc<Inner>,
    stream: Box<dyn PipeStream>,
    conn: Conn,
    rx: mpsc::UnboundedReceiver<WriteOp>,
) {
    let (mut rd, wr) = tokio::io::split(stream);
    let writer = tokio::spawn(write_loop(wr, rx, conn.clone()));
    let mut reader = MessageReader::new();
    let mut ok = false;
    let mut hello_waited = false;
    let hello_timer = tokio::time::sleep(Duration::from_millis(inner.hello_timeout_ms));
    tokio::pin!(hello_timer);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            biased;
            _ = conn.cancel.cancelled() => break,
            _ = &mut hello_timer, if !ok && !hello_waited => {
                hello_waited = true;
                inner.reject(&conn, "no HELLO");
            }
            read = rd.read(&mut buffer) => match read {
                // The other end closed the pipe, or it broke.
                Ok(0) | Err(_) => break,
                Ok(n) => inner.on_data(&conn, &mut reader, &mut ok, &buffer[..n]).await,
            },
        }
    }
    // 'close': both halves of the pipe are let go of before anyone is told.
    conn.destroy();
    drop(rd);
    let _ = writer.await;
    let was_client = {
        let mut st = inner.st.lock();
        if st.pending.as_ref().is_some_and(|p| p.id == conn.id) {
            st.pending = None;
        }
        st.client.as_ref().is_some_and(|c| c.id == conn.id)
    };
    if was_client {
        inner.gone("pipe closed");
    }
}

async fn accept_loop(
    inner: Arc<Inner>,
    mut listener: Box<dyn PipeListener>,
    cancel: CancellationToken,
    stopped: tokio::sync::oneshot::Sender<()>,
) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok(stream) => inner.on_connection(stream),
                Err(err) => {
                    if cancel.is_cancelled() {
                        break;
                    }
                    inner.log.warn_with("ingame pipe: server error", err);
                    // A pipe that keeps failing must not spin.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
    drop(listener);
    let _ = stopped.send(());
}

struct Server(Arc<Inner>);

#[async_trait]
impl PipeServer for Server {
    fn name(&self) -> String {
        self.0.name.clone()
    }

    fn token(&self) -> String {
        self.0.token.clone()
    }

    async fn listen(&self) -> anyhow::Result<()> {
        let inner = &self.0;
        if inner.st.lock().closed {
            anyhow::bail!("closed");
        }
        let listener = inner.net.listen(&inner.name)?;
        let cancel = CancellationToken::new();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
        {
            let mut st = inner.st.lock();
            if st.closed {
                anyhow::bail!("closed");
            }
            st.runtime = Some(tokio::runtime::Handle::current());
            st.server = Some(ServerHandle {
                cancel: cancel.clone(),
                stopped: async move {
                    let _ = stopped_rx.await;
                }
                .boxed()
                .shared(),
            });
        }
        tokio::spawn(accept_loop(inner.clone(), listener, cancel, stopped_tx));
        Ok(())
    }

    fn connected(&self) -> bool {
        self.0
            .st
            .lock()
            .client
            .as_ref()
            .is_some_and(|c| !c.destroyed())
    }

    fn hello(&self) -> Option<HelloPayload> {
        self.0.st.lock().accepted.clone()
    }

    fn send(&self, r#type: u32, json: Option<&Value>) -> bool {
        self.0.send(r#type, json)
    }

    fn send_frame(&self, message: Vec<u8>) -> bool {
        let Some(c) = self.0.st.lock().client.clone() else {
            return false;
        };
        if c.destroyed() {
            return false;
        }
        if c.queued.load(Ordering::SeqCst) > FRAME_BACKLOG_BYTES {
            return false;
        }
        c.write(message)
    }

    fn on(&self, event: PipeServerEvent, listener: PipeServerListener) -> Unsubscribe {
        let inner = self.0.clone();
        let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        inner
            .listeners
            .lock()
            .entry(event)
            .or_default()
            .push((id, listener));
        Box::new(move || {
            if let Some(set) = inner.listeners.lock().get_mut(&event) {
                set.retain(|(listener_id, _)| *listener_id != id);
            }
        })
    }

    fn close(&self) {
        let inner = &self.0;
        {
            let mut st = inner.st.lock();
            if st.closed {
                return;
            }
            st.closed = true;
        }
        let _ = inner.stop_server();
        let (pending, client, runtime) = {
            let mut st = inner.st.lock();
            (st.pending.take(), st.client.clone(), st.runtime.clone())
        };
        if let Some(pending) = pending {
            pending.destroy();
        }
        if let Some(c) = client {
            // DETACH is written before the pipe closes; the DLL closes its end on it.
            inner.send(ToDll::DETACH, None);
            inner.st.lock().client = None;
            c.end();
            match runtime {
                Some(runtime) => {
                    runtime.spawn(async move {
                        tokio::time::sleep(Duration::from_millis(1000)).await;
                        c.destroy();
                    });
                }
                None => c.destroy(),
            }
        }
        inner.gone("closed by PlayOut");
    }
}

pub fn create_pipe_server(deps: PipeServerDeps) -> Arc<dyn PipeServer> {
    let random = deps.random.unwrap_or_else(|| Arc::new(random_bytes));
    let name = format!("{PIPE_PREFIX}{}", hex::encode(random(16)));
    let token = hex::encode(random(32));
    Arc::new(Server(Arc::new(Inner {
        log: deps.log,
        game_pid: deps.game_pid,
        net: deps.net.unwrap_or_else(|| Arc::new(SystemPipeNet)),
        ping_ms: deps.ping_ms.unwrap_or(PING_MS),
        pong_timeout_ms: deps.pong_timeout_ms.unwrap_or(PONG_TIMEOUT_MS),
        hello_timeout_ms: deps.hello_timeout_ms.unwrap_or(HELLO_TIMEOUT_MS),
        name,
        token,
        listeners: Mutex::new(HashMap::new()),
        next_id: AtomicU64::new(1),
        st: Mutex::new(State {
            server: None,
            pending: None,
            client: None,
            accepted: None,
            closed: false,
            gone_sent: false,
            ping: None,
            last_pong: Instant::now(),
            runtime: None,
        }),
    })))
}
