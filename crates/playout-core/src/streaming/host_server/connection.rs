//! The service's connections: the listener, the TLS handshakes, the caps, the timeouts and the downloads being sent.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use indexmap::IndexMap;
use parking_lot::Mutex;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::ServerConfig;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::body::http_error;
use super::{
    HostServer, HostServerDeps, HostServerDepsTls, MAX_CONNECTIONS, MAX_CONNECTIONS_PER_ADDRESS,
    MAX_FILE_STREAMS_PER_CLIENT, RECENT_SEND_MS,
};
use crate::util::fs::error_code;

/// Socket inactivity limit: above the 90 s a Moonlight pairing approval may take.
const SOCKET_TIMEOUT: Duration = Duration::from_millis(120_000);
/// How long a TLS handshake, a request's headers, and a whole request may take to arrive. Receiving a request never
/// needs long (an Emulation folder upload comes in pieces small enough for it); a slow sender must not hold a slot for
/// minutes. Only the request counts, not the answer, so ROM downloads and the 90 s Moonlight approval are fine.
pub(super) const HEADERS_TIMEOUT: Duration = Duration::from_millis(15_000);
/// How long a connection stays open for another request after an answer.
const KEEP_ALIVE_TIMEOUT: Duration = Duration::from_millis(5_000);
/// Emulation folder sync answers that hash files first (an authenticated client only).
const EMULATION_SLOW: Duration = Duration::from_millis(30 * 60_000);
const MAX_HEADERS: usize = 50;
/// Node's listen() backlog.
const BACKLOG: i32 = 511;
/// How long the listener rests after an accept that failed (out of sockets), so it does not spin.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

// ---------------------------------------------------------------------------------------------------------------------
// One connection

struct Idle {
    last_activity: Instant,
    timeout: Duration,
}

/// What the requests of one connection share with it: its idle timeout (Node's `socket.setTimeout`) and its end.
pub(super) struct Connection {
    /// The caller's address, an IPv4 one in its own form.
    pub address: String,
    idle: Mutex<Idle>,
    timeout_changed: Notify,
    /// The last answer is written, and only has to leave.
    answered: AtomicBool,
    destroyed: CancellationToken,
}

impl Connection {
    fn new(address: String, destroyed: CancellationToken) -> Self {
        Connection {
            address,
            idle: Mutex::new(Idle {
                last_activity: Instant::now(),
                timeout: SOCKET_TIMEOUT,
            }),
            timeout_changed: Notify::new(),
            answered: AtomicBool::new(false),
            destroyed,
        }
    }

    fn touch(&self) {
        self.idle.lock().last_activity = Instant::now();
    }

    fn set_timeout(&self, timeout: Duration) {
        *self.idle.lock() = Idle {
            last_activity: Instant::now(),
            timeout,
        };
        self.timeout_changed.notify_one();
    }

    /// A request came in: the connection has the full idle limit again.
    pub fn request_started(&self) {
        self.answered.store(false, Ordering::SeqCst);
        self.set_timeout(SOCKET_TIMEOUT);
    }

    /// Hashing a large folder the first time is quiet for minutes: the idle limit would drop the connection.
    pub fn allow_slow_answer(&self) {
        self.set_timeout(EMULATION_SLOW);
    }

    /// The answer is written; once it has left ([`Connection::flushed`]) the connection only waits for the next
    /// request.
    pub fn answered(&self) {
        self.answered.store(true, Ordering::SeqCst);
    }

    fn flushed(&self) {
        if self.answered.swap(false, Ordering::SeqCst) {
            self.set_timeout(KEEP_ALIVE_TIMEOUT);
        }
    }

    /// Close the connection now, whatever it is doing.
    pub fn destroy(&self) {
        self.destroyed.cancel();
    }

    /// Resolves when nothing went over the connection for its idle limit.
    async fn timed_out(&self) {
        loop {
            let until = {
                let idle = self.idle.lock();
                idle.last_activity + idle.timeout
            };
            if until <= Instant::now() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep_until(until) => {}
                _ = self.timeout_changed.notified() => {}
            }
        }
    }
}

/// The connection's stream, telling its [`Connection`] of everything that goes over it.
struct WatchedIo<S> {
    stream: S,
    connection: Arc<Connection>,
}

impl<S: AsyncRead + Unpin> AsyncRead for WatchedIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.connection.touch();
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WatchedIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        if matches!(result, Poll::Ready(Ok(n)) if n > 0) {
            self.connection.touch();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.connection.flushed();
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Downloads

#[derive(Default)]
struct Downloads {
    /// Open downloads per client.
    streams: HashMap<String, usize>,
    /// Files being sent to a client now, with how many downloads of each are open.
    sending: IndexMap<PathBuf, usize>,
    /// When each file last finished sending (files_being_sent counts it for RECENT_SEND_MS more).
    last_sent: IndexMap<PathBuf, i64>,
}

/// One download of a file to a client, counted until this is dropped.
pub(super) struct FileSend {
    server: Arc<Server>,
    client: String,
    file: PathBuf,
}

impl Drop for FileSend {
    fn drop(&mut self) {
        let now = self.server.now();
        let mut downloads = self.server.downloads.lock();
        let downloads = &mut *downloads;
        let left = downloads
            .sending
            .get(&self.file)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        if left > 0 {
            downloads.sending.insert(self.file.clone(), left);
        } else {
            downloads.sending.shift_remove(&self.file);
        }
        downloads.last_sent.insert(self.file.clone(), now);
        let open = downloads
            .streams
            .get(&self.client)
            .copied()
            .unwrap_or(1)
            .saturating_sub(1);
        if open > 0 {
            downloads.streams.insert(self.client.clone(), open);
        } else {
            downloads.streams.remove(&self.client);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The service

/// What the requests need of the service.
pub(super) struct Server {
    pub deps: HostServerDeps,
    downloads: Mutex<Downloads>,
}

impl Server {
    pub fn now(&self) -> i64 {
        match &self.deps.now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    /// Count a download of `file` for `client`; refused while the client has as many open as it may.
    pub fn start_send(self: &Arc<Self>, client: &str, file: PathBuf) -> anyhow::Result<FileSend> {
        let mut downloads = self.downloads.lock();
        let open = downloads.streams.get(client).copied().unwrap_or(0);
        if open >= MAX_FILE_STREAMS_PER_CLIENT {
            return Err(http_error(429, "too-many-downloads"));
        }
        downloads.streams.insert(client.to_string(), open + 1);
        *downloads.sending.entry(file.clone()).or_insert(0) += 1;
        Ok(FileSend {
            server: self.clone(),
            client: client.to_string(),
            file,
        })
    }
}

/// Open connections per remote address, for MAX_CONNECTIONS and MAX_CONNECTIONS_PER_ADDRESS.
#[derive(Default)]
struct Slots(Mutex<HashMap<IpAddr, usize>>);

/// One connection's place among them, free again when this is dropped.
struct Slot {
    slots: Arc<Slots>,
    from: IpAddr,
}

impl Slots {
    fn take(self: &Arc<Self>, from: IpAddr) -> Option<Slot> {
        let mut open = self.0.lock();
        if open.values().sum::<usize>() >= MAX_CONNECTIONS {
            return None;
        }
        let here = open.entry(from).or_insert(0);
        if *here >= MAX_CONNECTIONS_PER_ADDRESS {
            return None;
        }
        *here += 1;
        Some(Slot {
            slots: self.clone(),
            from,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = self.slots.0.lock();
        if let Some(here) = open.get_mut(&self.from) {
            *here -= 1;
            if *here == 0 {
                open.remove(&self.from);
            }
        }
    }
}

/// The service while it listens.
struct Running {
    stop: CancellationToken,
    tasks: TaskTracker,
}

pub(super) struct HttpsHostServer {
    server: Arc<Server>,
    bound_port: AtomicU16,
    running: tokio::sync::Mutex<Option<Running>>,
}

impl HttpsHostServer {
    pub fn new(deps: HostServerDeps) -> Self {
        HttpsHostServer {
            bound_port: AtomicU16::new(deps.port),
            server: Arc::new(Server {
                deps,
                downloads: Mutex::new(Downloads::default()),
            }),
            running: tokio::sync::Mutex::new(None),
        }
    }
}

fn tls_config(tls: &HostServerDepsTls) -> anyhow::Result<ServerConfig> {
    let certs = CertificateDer::pem_slice_iter(tls.cert.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| anyhow::anyhow!("the host certificate cannot be read: {err}"))?;
    let key = PrivateKeyDer::from_pem_slice(tls.key.as_bytes())
        .map_err(|err| anyhow::anyhow!("the host certificate's key cannot be read: {err}"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

fn bind_to(address: SocketAddr, dual_stack: bool) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    if dual_stack {
        socket.set_only_v6(false)?;
    }
    // As libuv does: a port in TIME_WAIT can be taken again. On Windows the option means something else (two programs
    // on one port), so it stays off there.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(BACKLOG)?;
    TcpListener::from_std(socket.into())
}

/// Listen on `host` (default: every interface, IPv6 and IPv4; IPv4 alone where there is no IPv6).
async fn bind(host: Option<&str>, port: u16) -> io::Result<TcpListener> {
    let Some(host) = host else {
        let all = SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0));
        return match bind_to(all, true) {
            Err(err) if err.kind() != io::ErrorKind::AddrInUse => {
                bind_to(SocketAddr::from(([0, 0, 0, 0], port)), false)
            }
            bound => bound,
        };
    };
    let address = tokio::net::lookup_host((host, port))
        .await?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}")))?;
    bind_to(address, false)
}

/// The caller's address as text (`127.0.0.1`, not `::ffff:127.0.0.1`).
fn remote_address(from: IpAddr) -> String {
    from.to_canonical().to_string()
}

async fn serve(
    server: Arc<Server>,
    stream: TcpStream,
    from: IpAddr,
    acceptor: TlsAcceptor,
    destroyed: CancellationToken,
) {
    let _ = stream.set_nodelay(true);
    let handshake = tokio::time::timeout(HEADERS_TIMEOUT, acceptor.accept(stream));
    let tls = tokio::select! {
        _ = destroyed.cancelled() => return,
        // Port scans, wrong protocols and clients that drop the handshake: not worth a log line each.
        done = handshake => match done {
            Ok(Ok(tls)) => tls,
            _ => return,
        },
    };
    let connection = Arc::new(Connection::new(remote_address(from), destroyed));
    let io = TokioIo::new(WatchedIo {
        stream: tls,
        connection: connection.clone(),
    });
    let service = {
        let connection = connection.clone();
        service_fn(move |request| server.clone().answer(request, connection.clone()))
    };
    let serving = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADERS_TIMEOUT)
        .max_headers(MAX_HEADERS)
        .title_case_headers(true)
        .serve_connection(io, service);
    tokio::select! {
        // A client that goes away mid-answer is normal (cancel, sleep); nothing to report.
        _ = serving => {}
        _ = connection.timed_out() => {}
        _ = connection.destroyed.cancelled() => {}
    }
}

#[async_trait]
impl HostServer for HttpsHostServer {
    async fn listen(&self) -> anyhow::Result<()> {
        let mut running = self.running.lock().await;
        if running.is_some() {
            return Ok(());
        }
        let deps = &self.server.deps;
        let acceptor = TlsAcceptor::from(Arc::new(tls_config(&deps.tls)?));
        let listener = bind(deps.host.as_deref(), deps.port).await.map_err(|err| {
            let message = format!(
                "listen {}: {err} {}:{}",
                error_code(&err),
                deps.host.as_deref().unwrap_or("::"),
                deps.port
            );
            anyhow::Error::from(err).context(message)
        })?;
        let port = listener.local_addr()?.port();
        self.bound_port.store(port, Ordering::SeqCst);
        deps.log
            .info(format!("host service listening on port {port}"));

        let stop = CancellationToken::new();
        let tasks = TaskTracker::new();
        let slots = Arc::new(Slots::default());
        tasks.spawn({
            let (server, stop, tasks) = (self.server.clone(), stop.clone(), tasks.clone());
            async move {
                loop {
                    let accepted = tokio::select! {
                        _ = stop.cancelled() => return,
                        accepted = listener.accept() => accepted,
                    };
                    match accepted {
                        Ok((stream, peer)) => {
                            let from = peer.ip();
                            // Over a cap: dropped, which closes it.
                            let Some(slot) = slots.take(from) else {
                                continue;
                            };
                            let served = serve(
                                server.clone(),
                                stream,
                                from,
                                acceptor.clone(),
                                stop.child_token(),
                            );
                            tasks.spawn(async move {
                                served.await;
                                drop(slot);
                            });
                        }
                        // The peer hung up before it was accepted.
                        Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => {}
                        Err(err) if err.kind() == io::ErrorKind::ConnectionReset => {}
                        Err(err) => {
                            server.deps.log.error_with("host server error:", &err);
                            tokio::time::sleep(ACCEPT_RETRY).await;
                        }
                    }
                }
            }
        });
        *running = Some(Running { stop, tasks });
        Ok(())
    }

    async fn close(&self) {
        let Some(running) = self.running.lock().await.take() else {
            return;
        };
        running.stop.cancel();
        running.tasks.close();
        running.tasks.wait().await;
    }

    fn port(&self) -> u16 {
        self.bound_port.load(Ordering::SeqCst)
    }

    fn files_being_sent(&self) -> Vec<PathBuf> {
        let since = self.server.now() - RECENT_SEND_MS;
        let mut downloads = self.server.downloads.lock();
        downloads.last_sent.retain(|_, at| *at >= since);
        let mut files: Vec<PathBuf> = downloads.sending.keys().cloned().collect();
        for file in downloads.last_sent.keys() {
            if !downloads.sending.contains_key(file) {
                files.push(file.clone());
            }
        }
        files
    }
}

impl Drop for HttpsHostServer {
    fn drop(&mut self) {
        // Nothing can close it any more.
        if let Some(running) = self.running.get_mut() {
            running.stop.cancel();
        }
    }
}
