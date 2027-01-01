// The client side of the host service. The host's certificate is self-signed, so the usual CA check is off and the
// certificate is pinned instead: before a single byte of a request (the bearer token included) is written, the
// fingerprint the server presented is compared with the one stored when pairing, and the connection is dropped when
// they differ. Only probe() (reading /v1/info of a host not paired yet) connects without a pin, and it only reads.

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper::header::{
    HeaderMap, ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, RANGE,
};
use hyper::Method;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, IpAddr, Ipv4Addr, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufWriter, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use super::emulation_sync::types::{
    EmulationCommit, EmulationDelete, EmulationManifest, EmulationTransport,
};
use super::host_achievements::MAX_ACHIEVEMENTS_BODY_BYTES;
use super::host_server::{
    HostInfo, MediaKindParam, RomFileList, StreamStatus, ROM_DOWNLOAD_STREAMS,
};
use super::pairing::pairing_proof;
use super::tls::same_fingerprint;
use crate::achievements::gog::js::{encode_uri_component as id, js_slice_start};
use crate::emulator_setup::download::AbortError;
use crate::favorites::favorites_file::without_lone_surrogates;
use crate::i18n::t_main;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostClientDeps {
    /// Per-request limit for JSON calls (default 15 s). Downloads use it as an inactivity limit instead.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PairResponse {
    pub host_id: String,
    pub host_name: String,
    pub token: String,
    pub fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ip: Option<String>,
}

#[derive(Clone, Default)]
pub struct DownloadOptions {
    /// Bytes `dest` already holds; asks the host for the rest (`Range: bytes=<from>-`) and appends.
    pub from: Option<u64>,
    /// Bytes appended since the last call (a delta).
    pub on_bytes: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    pub signal: Option<CancellationToken>,
    /// Refuse a whole-file (200) answer to a ranged request instead of starting `dest` over. ROM downloads use it:
    /// their caller checks every byte against the size the host listed, and a restart would count the file twice.
    pub strict_range: Option<bool>,
}

/// [`HostConnection::library_at`]: the host's offer and its clock (unchecked; None from an older host).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LibraryAt {
    pub games: Vec<Value>,
    pub now: Option<Value>,
}

/// An image of a host's game ([`HostConnection::media`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMedia {
    pub data: Vec<u8>,
    pub type_: String,
}

/// The host is ready to stream ([`HostConnection::prepare_stream`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedStream {
    pub app: String,
    pub sunshine_port: u16,
    /// The host's reason a stream from this network may fail (its stream ports are not forwarded).
    pub warning: Option<String>,
}

/// The host's answer to this PC's IGDB login ([`HostConnection::igdb_login`]).
#[derive(Debug, Clone, PartialEq)]
pub enum IgdbLoginAnswer {
    /// The host's IGDB login and clock (unchecked).
    Answer(Map<String, Value>),
    /// The host does not share logins.
    Off,
    /// A PlayOut from before this sync (the IGDB login is then filled from logins() like the others).
    Old,
}

/// [`HostConnection::review_scores`]: how many the host took, and its clock (unchecked).
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewScoresAnswer {
    pub taken: Value,
    pub now: Option<Value>,
}

/// What [`HostConnection::steam_achievements`] sends.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SteamAchievementsRequest {
    pub reads: Vec<Value>,
    pub since: i64,
    /// Sent as `null` when this PC has none.
    pub steam_id64: Option<String>,
    pub now: i64,
}

/// The host's side of the Steam achievements exchange (unchecked).
#[derive(Debug, Clone, PartialEq)]
pub struct SteamAchievementsAnswer {
    pub reads: Value,
    pub up_to: Value,
    pub steam_id64: Value,
    pub taken: Value,
    pub now: Option<Value>,
}

/// [`HostConnection::library_tabs`]: the host's copy of the tabs, and its clock (unchecked).
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryTabsAnswer {
    pub doc: Value,
    pub now: Option<Value>,
}

/// [`HostConnection::favorites`]: the host's favourites, and its clock (unchecked).
#[derive(Debug, Clone, PartialEq)]
pub struct FavoritesAnswer {
    pub entries: Value,
    pub now: Option<Value>,
}

/// What [`HostConnection::playtime`] sends.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlaytimeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub want: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub games: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Value>,
    pub now: i64,
}

/// The host's side of the play time exchange (unchecked).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaytimeAnswer {
    pub took: Option<Value>,
    pub sessions: Value,
    pub next: Value,
    pub more: Option<Value>,
    pub now: Option<Value>,
    pub recent: Option<Value>,
}

// What [`HostConnection::moonlight_pair`] answers: the host's own answer type.
pub use super::host_server::MoonlightPairAnswer;

/// One paired host, as this PC calls it.
///
/// PORT-NOTE: the TS interface had optional methods ("absent on test doubles"), and its callers treated an absent one
/// as an older host. Here they have default bodies that answer as that older host does.
#[async_trait]
pub trait HostConnection: Send + Sync {
    async fn info(&self) -> anyhow::Result<HostInfo>;
    /// The host's offer (HostGame[] from remote_library.rs).
    async fn library(&self) -> anyhow::Result<Vec<Value>>;
    /// The same offer with the host's clock (`now`, unchecked; absent from an older host): the games' last played are
    /// dated on it, and shown only with it. By default `library()` is asked, as of a host with no clock.
    async fn library_at(&self) -> anyhow::Result<LibraryAt> {
        Ok(LibraryAt {
            games: self.library().await?,
            now: None,
        })
    }
    /// Ask the host to rescan its library (it answers at once; `scan_running` tells when it is done).
    async fn scan(&self) -> anyhow::Result<()>;
    async fn scan_running(&self) -> anyhow::Result<bool>;
    async fn media(&self, game_id: &str, kind: MediaKindParam)
        -> anyhow::Result<Option<HostMedia>>;
    async fn rom_files(&self, game_id: &str) -> anyhow::Result<RomFileList>;
    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()>;
    /// Many downloads in a row (a game's files, its texture packs) over a few kept-alive connections, each checked
    /// against the pin when it opens. close() when done. None by default: download_file per file.
    fn download_session(&self) -> Option<Arc<dyn DownloadSession>> {
        None
    }
    /// `warning`: the host's reason a stream from this network may fail (its stream ports are not forwarded).
    async fn prepare_stream(&self, game_id: &str) -> anyhow::Result<PreparedStream>;
    async fn stop_stream(&self) -> anyhow::Result<()>;
    /// The host's recent launch failure for this PC, if any (reported once).
    async fn stream_status(&self) -> anyhow::Result<StreamStatus>;
    /// The host's metadata and RetroAchievements logins (host_logins.rs), unchecked; None when the host does not
    /// share them (switched off, or a PlayOut from before 0.1.129).
    async fn logins(&self) -> anyhow::Result<Option<Value>>;
    /// The IGDB login sync (igdb_login_sync.rs): send this PC's IGDB login and its clock, get the host's (unchecked).
    async fn igdb_login(&self, _login: &Value) -> anyhow::Result<IgdbLoginAnswer> {
        Ok(IgdbLoginAnswer::Old)
    }
    /// The IGDB review scores sync (review_scores_sync.rs): send this PC's IGDB scores of host games the host has none
    /// for (by the host's offered ids) and its clock; get how many the host took. None from an older PlayOut.
    async fn review_scores(
        &self,
        _scores: &[Value],
        _now: i64,
    ) -> anyhow::Result<Option<ReviewScoresAnswer>> {
        Ok(None)
    }
    /// The Steam achievements scan's answers (steam_achievements_sync.rs): this PC's newer answers out, the host's
    /// read after `since` (the host's clock) back. None for a host without the sync (older) or that is this PC's
    /// client.
    async fn steam_achievements(
        &self,
        _body: &SteamAchievementsRequest,
    ) -> anyhow::Result<Option<SteamAchievementsAnswer>> {
        Ok(None)
    }
    /// The Library tabs sync (library_tabs_sync.rs): send this PC's copy and its clock, get the host's (unchecked) and
    /// the host's clock. None when the host does not sync them (switched off, or an older PlayOut).
    async fn library_tabs(
        &self,
        _doc: &Value,
        _now: i64,
    ) -> anyhow::Result<Option<LibraryTabsAnswer>> {
        Ok(None)
    }
    /// The favourites sync (favorites_sync.rs): send this PC's proposed favourites (by the host's offered ids) and its
    /// clock, get every favourite (or changed) game of the host (unchecked) and the host's clock. None when the host
    /// does not sync them (switched off, or an older PlayOut).
    async fn favorites(
        &self,
        _entries: &[Value],
        _now: i64,
    ) -> anyhow::Result<Option<FavoritesAnswer>> {
        Ok(None)
    }
    /// The play time sync (playtime_sync.rs): send this PC's sessions (by the host's offered ids) and/or ask for the
    /// host's sessions of `games` after `after`; get the host's answer (unchecked). `recent`: the last played of this
    /// PC's store games the host does not offer, answered with the other PCs' of the games in `want`
    /// (recency_relay.rs; an older host answers none). None when the host does not sync play time (switched off, or an
    /// older PlayOut).
    async fn playtime(&self, _request: &PlaytimeRequest) -> anyhow::Result<Option<PlaytimeAnswer>> {
        Ok(None)
    }
    /// A game's achievements list from the host (by its offered id), unchecked (host_achievements.rs
    /// sanitize_achievements_info); None when the host has none for it or is an older PlayOut.
    async fn achievements(&self, _game_id: &str) -> anyhow::Result<Option<Value>> {
        Ok(None)
    }
    async fn moonlight_pair(&self, pin: Option<&str>) -> anyhow::Result<MoonlightPairAnswer>;
    async fn unpair(&self) -> anyhow::Result<()>;
    /// The Emulation folder sync with this host (emulation_sync/).
    fn emulation(&self) -> Arc<dyn EmulationTransport>;
}

#[async_trait]
pub trait DownloadSession: Send + Sync {
    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()>;
    /// Connections opened so far (each one pin-checked).
    fn connections_opened(&self) -> usize;
    fn close(&self);
}

/// Connections a download session keeps open at most (its caller fetches small files this many at a time).
const SESSION_SOCKETS: usize = ROM_DOWNLOAD_STREAMS;

/// What [`HostClient::probe`] saw.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeResult {
    pub info: HostInfo,
    pub fingerprint: String,
}

/// The host [`HostClient::connect`] talks to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectOptions {
    pub address: String,
    pub port: u16,
    pub fingerprint: String,
    pub token: String,
}

#[async_trait]
pub trait HostClient: Send + Sync {
    async fn probe(&self, address: &str, port: u16) -> anyhow::Result<ProbeResult>;
    async fn pair(
        &self,
        address: &str,
        port: u16,
        pin: &str,
        client_id: &str,
        client_name: &str,
    ) -> anyhow::Result<PairResponse>;
    fn connect(&self, target: ConnectOptions) -> Arc<dyn HostConnection>;
}

/// The host answered with an error (`code` is its `{ error }`, e.g. 'wrong-pin', 'busy', 'unauthorized').
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HostRequestError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl HostRequestError {
    pub fn new(status: u16, code: impl Into<String>, message: Option<&str>) -> Self {
        let code = code.into();
        let message = match message {
            Some(message) if !message.is_empty() => message.to_string(),
            _ => format!("The host answered {status} ({code})"),
        };
        HostRequestError {
            status,
            code,
            message,
        }
    }
}

/// The host presented a different certificate than the one paired with: not the same computer, or someone between.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CertificateMismatchError {
    pub seen: String,
    message: String,
}

impl CertificateMismatchError {
    pub fn new(seen: impl Into<String>) -> Self {
        CertificateMismatchError {
            seen: seen.into(),
            message: t_main("mainStreaming.client.certificateChanged", None),
        }
    }
}

const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEDIA_BYTES: usize = 25 * 1024 * 1024;
/// An error answer (a small JSON object) is read up to this size.
const MAX_ERROR_BYTES: usize = 64 * 1024;
/// The host waits up to 90 s for Moonlight's pairing request.
const MOONLIGHT_PAIR_TIMEOUT_MS: u64 = 100_000;
/// Asked right after a stream closed: a host that does not answer quickly changes nothing.
const STREAM_STATUS_TIMEOUT_MS: u64 = 3_000;
/// A TLS handshake on a LAN takes milliseconds; anything this slow is the wrong machine or none at all.
const HANDSHAKE_TIMEOUT_MS: u64 = 15_000;
/// Hashing a large Emulation folder, or a large upload, on the host.
const EMULATION_MANIFEST_TIMEOUT_MS: u64 = 30 * 60_000;
/// Reading a list from Steam or RetroAchievements first, or a large exchange, on the host.
const SLOW_CALL_TIMEOUT_MS: u64 = 30_000;
/// How long a kept connection may wait for its next request when the host does not say (`Keep-Alive: timeout=`): the
/// host closes one after 5 s, and a request sent just then would be lost.
const KEPT_IDLE: Duration = Duration::from_secs(4);
/// Bytes of a download gathered before they are written to the file.
const FILE_BUFFER_BYTES: usize = 256 * 1024;

fn too_slow() -> anyhow::Error {
    anyhow!("The host did not answer in time")
}

fn unreadable() -> anyhow::Error {
    anyhow!(t_main("mainStreaming.client.unreadable", None))
}

fn closed_connection() -> anyhow::Error {
    anyhow!("The host closed the connection")
}

/// A request or an answer cut short, in plain words when the host (or the network) just went away.
fn broken(e: hyper::Error) -> anyhow::Error {
    let gone = e.is_incomplete_message()
        || std::error::Error::source(&e)
            .and_then(|cause| cause.downcast_ref::<io::Error>())
            .is_some_and(|cause| {
                matches!(
                    cause.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::BrokenPipe
                )
            });
    if gone {
        closed_connection()
    } else {
        e.into()
    }
}

fn too_much_data() -> anyhow::Error {
    anyhow!(t_main("mainStreaming.client.tooMuchData", None))
}

// ---------------------------------------------------------------------------
// The connection
// ---------------------------------------------------------------------------

/// Takes any certificate: the caller compares its fingerprint with the pin right after the handshake, before anything
/// is sent. The handshake's signature is still checked, so the server does hold that certificate's key.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// TLS 1.2 or later, no SNI (not allowed for IP addresses, and the host does not use it), and no session reuse, so
/// every connection is checked against a full handshake's certificate.
static TLS: LazyLock<Result<Arc<ClientConfig>, rustls::Error>> = LazyLock::new(|| {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    config.enable_sni = false;
    config.resumption = Resumption::disabled();
    Ok(Arc::new(config))
});

/// A TLS connection over `stream` with whatever certificate the host presents. The caller checks it.
async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> anyhow::Result<TlsStream<S>> {
    let config = TLS.as_ref().map_err(|e| anyhow!(e.clone()))?.clone();
    // Never sent (no SNI) and never checked (the pin is): any name does, so an address that is no DNS name works.
    let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::from([127, 0, 0, 1])));
    TlsConnector::from(config)
        .connect(name, stream)
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => closed_connection(),
            _ => anyhow::Error::from(e),
        })
}

/// A plain TLS connection for the tests that write their requests by hand.
#[cfg(test)]
pub(super) async fn unpinned_tls(tcp: TcpStream) -> anyhow::Result<TlsStream<TcpStream>> {
    handshake(tcp).await
}

/// When a connection last sent or received something: the request's limit is an inactivity limit, as a Node socket's
/// timeout is.
struct Activity(Mutex<Instant>);

impl Activity {
    fn touch(&self) {
        *self.0.lock() = Instant::now();
    }

    /// Resolves once nothing has moved for `limit` (never without one).
    async fn idle(&self, limit: Option<Duration>) {
        let Some(limit) = limit else {
            return std::future::pending().await;
        };
        loop {
            let until = *self.0.lock() + limit;
            if Instant::now() >= until {
                return;
            }
            tokio::time::sleep_until(until).await;
        }
    }
}

/// A TCP connection that notes when something moves on it.
struct WatchedStream {
    tcp: TcpStream,
    activity: Arc<Activity>,
}

impl WatchedStream {
    fn noted<T>(&self, polled: Poll<io::Result<T>>) -> Poll<io::Result<T>> {
        if matches!(polled, Poll::Ready(Ok(_))) {
            self.activity.touch();
        }
        polled
    }
}

impl AsyncRead for WatchedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let polled = Pin::new(&mut self.tcp).poll_read(cx, buf);
        self.noted(polled)
    }
}

impl AsyncWrite for WatchedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.tcp).poll_write(cx, buf);
        self.noted(polled)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.tcp).poll_write_vectored(cx, bufs);
        self.noted(polled)
    }

    fn is_write_vectored(&self) -> bool {
        self.tcp.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

/// The task that moves a connection's bytes; dropping it closes the connection.
struct ConnectionTask(JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An open connection that passed the pin check.
struct Connection {
    sender: SendRequest<Full<Bytes>>,
    activity: Arc<Activity>,
    _task: ConnectionTask,
}

struct KeptConnection {
    connection: Connection,
    until: Instant,
}

/// The connections of one call, or of one download session, each checked against `pin` before the request goes out.
/// `seen` gets the fingerprint of every connection (probe() reads it from there). No keep-alive unless asked (a
/// download session), where a kept connection is one that was checked when it opened.
///
/// Dropping it closes what it opened, a connection still in its handshake included.
struct PinnedAgent {
    pin: Option<String>,
    seen: Mutex<Option<String>>,
    /// Connections this agent opened that passed the pin check (tests).
    opened: AtomicUsize,
    /// Keep-alive: how many connections may be open at once. None: one connection per request, closed after it.
    slots: Option<Arc<Semaphore>>,
    kept: Mutex<Vec<KeptConnection>>,
    /// Set by destroy(): whatever still runs on this agent ends.
    destroyed: CancellationToken,
}

impl PinnedAgent {
    fn new(pin: Option<&str>, keep: Option<usize>) -> Arc<Self> {
        Arc::new(PinnedAgent {
            pin: pin.map(str::to_string),
            seen: Mutex::new(None),
            opened: AtomicUsize::new(0),
            slots: keep.map(|max_sockets| Arc::new(Semaphore::new(max_sockets))),
            kept: Mutex::new(Vec::new()),
            destroyed: CancellationToken::new(),
        })
    }

    /// Close every connection, those in use and those still in their handshake too.
    fn destroy(&self) {
        self.destroyed.cancel();
        self.kept.lock().clear();
    }

    /// A new connection, its certificate checked.
    async fn open(&self, address: &str, port: u16) -> anyhow::Result<Connection> {
        let tcp = TcpStream::connect((address, port)).await?;
        let _ = tcp.set_nodelay(true);
        let activity = Arc::new(Activity(Mutex::new(Instant::now())));
        let tls = handshake(WatchedStream {
            tcp,
            activity: activity.clone(),
        })
        .await?;
        let fingerprint = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|cert| hex::encode(Sha256::digest(cert.as_ref())))
            .ok_or_else(|| anyhow!(t_main("mainStreaming.client.noCertificate", None)))?;
        *self.seen.lock() = Some(fingerprint.clone());
        if let Some(pin) = &self.pin {
            if !same_fingerprint(&fingerprint, pin) {
                return Err(CertificateMismatchError::new(fingerprint).into());
            }
        }
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
        // A connection that breaks shows in the request that is using it.
        let task = tokio::spawn(async move {
            let _ = connection.await;
        });
        self.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Connection {
            sender,
            activity,
            _task: ConnectionTask(task),
        })
    }

    /// A connection kept from an earlier request that can take another one.
    async fn reuse(&self) -> Option<Connection> {
        loop {
            // Its own statement, so the lock is not held while waiting below.
            let kept = self.kept.lock().pop();
            let KeptConnection {
                mut connection,
                until,
            } = kept?;
            if Instant::now() < until && connection.sender.ready().await.is_ok() {
                connection.activity.touch();
                return Some(connection);
            }
        }
    }

    /// Keep a connection whose answer was read to its end, unless the host closes it.
    fn keep(&self, connection: Connection, headers: &HeaderMap) {
        if self.slots.is_none() || self.destroyed.is_cancelled() || connection.sender.is_closed() {
            return;
        }
        // Node's agent goes by the host's own `Keep-Alive: timeout=<s>`, a second less to be safe.
        let hinted = headers
            .get("keep-alive")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| {
                v.split(',')
                    .find_map(|part| part.trim().strip_prefix("timeout="))
            })
            .and_then(|seconds| seconds.trim().parse::<u64>().ok())
            .map(|seconds| Duration::from_secs(seconds.saturating_sub(1)));
        let until = Instant::now() + hinted.unwrap_or(KEPT_IDLE);
        self.kept.lock().push(KeptConnection { connection, until });
        // destroy() may have run between the check above and the push.
        if self.destroyed.is_cancelled() {
            self.kept.lock().clear();
        }
    }
}

// ---------------------------------------------------------------------------
// One request
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CallOptions {
    /// GET by default.
    method: Method,
    body: Option<Value>,
    /// Sent as is (an upload piece) instead of a JSON body.
    raw: Option<Bytes>,
    token: Option<String>,
    timeout_ms: Option<u64>,
    /// `Range: bytes=<from>-`.
    range_from: Option<u64>,
    signal: Option<CancellationToken>,
    /// A JSON answer larger than this is refused (default MAX_JSON_BYTES).
    max_bytes: Option<usize>,
}

impl CallOptions {
    fn post(body: Value) -> Self {
        CallOptions {
            method: Method::POST,
            body: Some(body),
            ..Default::default()
        }
    }
}

async fn cancelled(signal: Option<&CancellationToken>) {
    match signal {
        Some(signal) => signal.cancelled().await,
        None => std::future::pending().await,
    }
}

/// An answer whose body is still to be read. Dropping it closes its connection.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: Incoming,
    connection: Option<Connection>,
    agent: Arc<PinnedAgent>,
    /// The connection's place among the agent's sockets, given back with it.
    _slot: Option<OwnedSemaphorePermit>,
    limit: Option<Duration>,
    signal: Option<CancellationToken>,
}

impl Answer {
    /// The next piece of the body; None at its end, when the connection goes back to a kept-alive agent. One cut off
    /// before the end never does.
    async fn chunk(&mut self) -> anyhow::Result<Option<Bytes>> {
        loop {
            let Some(connection) = &self.connection else {
                return Ok(None);
            };
            // Time spent on the pieces before (a slow disk) is not the host's.
            connection.activity.touch();
            let activity = connection.activity.clone();
            let frame = tokio::select! {
                biased;
                _ = cancelled(self.signal.as_ref()) => Err(AbortError.into()),
                _ = self.agent.destroyed.cancelled() => Err(session_closed()),
                frame = self.body.frame() => match frame {
                    Some(Ok(frame)) => Ok(Some(frame)),
                    Some(Err(e)) => Err(broken(e)),
                    None => Ok(None),
                },
                _ = activity.idle(self.limit) => Err(too_slow()),
            };
            match frame {
                // Trailers are of no interest.
                Ok(Some(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        return Ok(Some(data));
                    }
                }
                Ok(None) => {
                    if let Some(connection) = self.connection.take() {
                        self.agent.keep(connection, &self.headers);
                    }
                    return Ok(None);
                }
                Err(e) => {
                    self.connection = None;
                    return Err(e);
                }
            }
        }
    }

    /// The whole body, of at most `max` bytes.
    async fn read(mut self, max: usize) -> anyhow::Result<Vec<u8>> {
        let declared = self
            .headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if declared > max as u64 {
            return Err(too_much_data());
        }
        let mut data = Vec::with_capacity(declared as usize);
        while let Some(chunk) = self.chunk().await? {
            if data.len() + chunk.len() > max {
                return Err(too_much_data());
            }
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    /// The error a refusal stands for.
    async fn into_error(self) -> anyhow::Error {
        let status = self.status;
        // Not JSON: the status says enough.
        let body: Value = self
            .read(MAX_ERROR_BYTES)
            .await
            .ok()
            .and_then(|data| parse_json(&data))
            .unwrap_or_default();
        let code = body.get("error").and_then(Value::as_str).unwrap_or("error");
        let message = body.get("message").and_then(Value::as_str);
        HostRequestError::new(status, code, message).into()
    }
}

fn session_closed() -> anyhow::Error {
    anyhow!(t_main("mainStreaming.client.sessionClosed", None))
}

/// `Host:` for an address (an IPv6 one goes in brackets).
fn host_header(address: &str, port: u16) -> String {
    if address.contains(':') {
        format!("[{address}]:{port}")
    } else {
        format!("{address}:{port}")
    }
}

/// The host's address, without the brackets an IPv6 one may be written in.
fn bare_address(address: &str) -> &str {
    let address = address.strip_prefix('[').unwrap_or(address);
    address.strip_suffix(']').unwrap_or(address)
}

fn build_request(
    agent: &PinnedAgent,
    address: &str,
    port: u16,
    path: &str,
    options: &CallOptions,
) -> anyhow::Result<hyper::Request<Full<Bytes>>> {
    let mut request = hyper::Request::builder()
        .method(options.method.clone())
        .uri(path)
        .header(HOST, host_header(address, port))
        .header(ACCEPT, "application/json")
        .header(
            CONNECTION,
            if agent.slots.is_some() {
                "keep-alive"
            } else {
                "close"
            },
        );
    if let Some(from) = options.range_from {
        request = request.header(RANGE, format!("bytes={from}-"));
    }
    if let Some(token) = options.token.as_deref().filter(|t| !t.is_empty()) {
        request = request.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let payload = match (&options.raw, &options.body) {
        (Some(raw), _) => Some((raw.clone(), "application/octet-stream")),
        (None, Some(body)) => Some((serde_json::to_vec(body)?.into(), "application/json")),
        (None, None) => None,
    };
    let body = match payload {
        Some((data, content_type)) => {
            request = request
                .header(CONTENT_TYPE, content_type)
                .header(CONTENT_LENGTH, data.len());
            data
        }
        None => Bytes::new(),
    };
    Ok(request.body(Full::new(body))?)
}

/// Send a request; its answer once the headers are in.
async fn send(
    agent: &Arc<PinnedAgent>,
    address: &str,
    port: u16,
    path: &str,
    options: CallOptions,
) -> anyhow::Result<Answer> {
    let signal = options.signal.clone();
    // Dropping the work closes its connection, one still in its handshake included, so a cancelled call never leaves
    // one behind.
    tokio::select! {
        biased;
        _ = cancelled(signal.as_ref()) => Err(AbortError.into()),
        _ = agent.destroyed.cancelled() => Err(session_closed()),
        answer = exchange(agent, bare_address(address), port, path, options) => answer,
    }
}

async fn exchange(
    agent: &Arc<PinnedAgent>,
    address: &str,
    port: u16,
    path: &str,
    options: CallOptions,
) -> anyhow::Result<Answer> {
    // No limit (or 0, as for a Node socket): only the handshake has one.
    let limit = options.timeout_ms.filter(|ms| *ms > 0);
    let slot = match &agent.slots {
        Some(slots) => Some(slots.clone().acquire_owned().await?),
        None => None,
    };
    let mut request = build_request(agent, address, port, path, &options)?;
    loop {
        // A wrong address that accepts TCP and then says nothing would hang the request forever without this.
        let handshake = limit
            .unwrap_or(HANDSHAKE_TIMEOUT_MS)
            .min(HANDSHAKE_TIMEOUT_MS);
        let connected = tokio::time::timeout(Duration::from_millis(handshake), async {
            match agent.reuse().await {
                Some(connection) => Ok((connection, true)),
                None => agent.open(address, port).await.map(|c| (c, false)),
            }
        });
        let (mut connection, reused) = connected.await.map_err(|_| too_slow())??;
        let limit = limit.map(Duration::from_millis);
        connection.activity.touch();
        let activity = connection.activity.clone();
        // hyper hands the request to the connection now: `connection` can move into the answer afterwards.
        let sent = connection.sender.try_send_request(request);
        let response = tokio::select! {
            biased;
            response = sent => response,
            _ = activity.idle(limit) => return Err(too_slow()),
        };
        match response {
            Ok(response) => {
                let (head, body) = response.into_parts();
                return Ok(Answer {
                    status: head.status.as_u16(),
                    headers: head.headers,
                    body,
                    connection: Some(connection),
                    agent: agent.clone(),
                    _slot: slot,
                    limit,
                    signal: options.signal,
                });
            }
            Err(mut e) => match e.take_message() {
                // The host closed a kept connection just before this request went out on it: nothing was sent.
                Some(unsent) if reused => request = unsent,
                _ => return Err(broken(e.into_error())),
            },
        }
    }
}

async fn json_value(
    agent: &Arc<PinnedAgent>,
    address: &str,
    port: u16,
    path: &str,
    options: CallOptions,
) -> anyhow::Result<Value> {
    let max_bytes = options.max_bytes.unwrap_or(MAX_JSON_BYTES);
    let answer = send(agent, address, port, path, options).await?;
    if answer.status >= 400 {
        return Err(answer.into_error().await);
    }
    let body = answer.read(max_bytes).await?;
    parse_json(&body).ok_or_else(unreadable)
}

/// `JSON.parse(body.toString('utf8'))`; None when it throws.
///
/// PORT-NOTE: JSON.parse takes half a surrogate pair (a title or a message a TypeScript host cut in the middle of an
/// emoji, which JSON.stringify writes as "\ud83d"), and Buffer.toString reads bytes that are no UTF-8 as U+FFFD.
/// serde_json refuses the whole answer for either, so one such text would lose the host's whole library: both are read
/// as U+FFFD here.
pub(super) fn parse_json(body: &[u8]) -> Option<Value> {
    serde_json::from_slice(body).ok().or_else(|| {
        let text = String::from_utf8_lossy(body);
        serde_json::from_str(&without_lone_surrogates(&text)).ok()
    })
}

/// An answer as its type; one that does not have its shape is unreadable.
fn typed<T: DeserializeOwned>(value: Value) -> anyhow::Result<T> {
    serde_json::from_value(value).map_err(|_| unreadable())
}

/// A field of an answer, None when it is absent (or the answer is no object).
fn take(value: &mut Value, field: &str) -> Option<Value> {
    value.get_mut(field).map(Value::take)
}

/// `value.field ?? null`.
fn take_or_null(value: &mut Value, field: &str) -> Value {
    take(value, field).unwrap_or_default()
}

/// `value.field ?? fallback`.
fn take_or(value: &mut Value, field: &str, fallback: Value) -> Value {
    take(value, field)
        .filter(|v| !v.is_null())
        .unwrap_or(fallback)
}

/// None for an answer the host refused with one of `statuses` (a sync switched off there, or an older host).
fn unless_refused(
    result: anyhow::Result<Value>,
    statuses: &[u16],
) -> anyhow::Result<Option<Value>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) => match e.downcast_ref::<HostRequestError>() {
            Some(refused) if statuses.contains(&refused.status) => Ok(None),
            _ => Err(e),
        },
    }
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// The [`HostClient`] over pinned TLS ([`create_host_client`]).
#[derive(Debug, Clone)]
pub struct PinnedHostClient {
    timeout_ms: u64,
}

pub fn create_host_client(deps: HostClientDeps) -> PinnedHostClient {
    PinnedHostClient {
        timeout_ms: deps.timeout_ms.unwrap_or(15_000),
    }
}

#[async_trait]
impl HostClient for PinnedHostClient {
    async fn probe(&self, address: &str, port: u16) -> anyhow::Result<ProbeResult> {
        let agent = PinnedAgent::new(None, None);
        let options = CallOptions {
            timeout_ms: Some(self.timeout_ms),
            ..Default::default()
        };
        let info = json_value(&agent, address, port, "/v1/info", options).await?;
        let fingerprint = agent
            .seen
            .lock()
            .clone()
            .ok_or_else(|| anyhow!(t_main("mainStreaming.client.noCertificate", None)))?;
        Ok(ProbeResult {
            info: typed(info)?,
            fingerprint,
        })
    }

    async fn pair(
        &self,
        address: &str,
        port: u16,
        pin: &str,
        client_id: &str,
        client_name: &str,
    ) -> anyhow::Result<PairResponse> {
        let seen = self.probe(address, port).await?;
        if !same_fingerprint(&seen.info.fingerprint, &seen.fingerprint) {
            // The host names its own certificate in /v1/info; a different one on the wire is something in between.
            return Err(CertificateMismatchError::new(seen.fingerprint).into());
        }
        let proof = pairing_proof(pin, &seen.fingerprint, client_id);
        // Pinned to the certificate the proof was made for, so it cannot be swapped between probe and pair.
        let agent = PinnedAgent::new(Some(&seen.fingerprint), None);
        let body = json!({ "clientId": client_id, "clientName": client_name, "proof": proof });
        let options = CallOptions {
            timeout_ms: Some(self.timeout_ms),
            ..CallOptions::post(body)
        };
        let res = json_value(&agent, address, port, "/v1/pair", options).await?;
        let text = |field: &str| res.get(field).and_then(Value::as_str).map(str::to_string);
        let given = |field: &str| text(field).filter(|t| !t.is_empty());
        let (Some(token), Some(host_id)) = (given("token"), given("hostId")) else {
            return Err(unreadable());
        };
        Ok(PairResponse {
            host_id,
            host_name: text("hostName").unwrap_or_default(),
            token,
            fingerprint: seen.fingerprint,
            external_ip: text("externalIp"),
        })
    }

    fn connect(&self, target: ConnectOptions) -> Arc<dyn HostConnection> {
        Arc::new(PinnedHostConnection {
            target,
            timeout_ms: self.timeout_ms,
        })
    }
}

/// One paired host over pinned TLS.
#[derive(Clone)]
struct PinnedHostConnection {
    target: ConnectOptions,
    timeout_ms: u64,
}

impl PinnedHostConnection {
    /// An agent for one request: its connection closes with it.
    fn agent(&self) -> Arc<PinnedAgent> {
        PinnedAgent::new(Some(&self.target.fingerprint), None)
    }

    /// The options with this host's token, and the usual limit unless the call has its own.
    fn authorized(&self, options: CallOptions) -> CallOptions {
        CallOptions {
            token: Some(self.target.token.clone()),
            timeout_ms: options.timeout_ms.or(Some(self.timeout_ms)),
            ..options
        }
    }

    async fn call(&self, path: &str, options: CallOptions) -> anyhow::Result<Value> {
        let ConnectOptions { address, port, .. } = &self.target;
        json_value(
            &self.agent(),
            address,
            *port,
            path,
            self.authorized(options),
        )
        .await
    }

    async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.call(path, CallOptions::default()).await
    }

    async fn send(
        &self,
        agent: &Arc<PinnedAgent>,
        path: &str,
        options: CallOptions,
    ) -> anyhow::Result<Answer> {
        let ConnectOptions { address, port, .. } = &self.target;
        send(agent, address, *port, path, self.authorized(options)).await
    }

    /// One ROM file (or its rest) through `agent`.
    async fn download(
        &self,
        agent: &Arc<PinnedAgent>,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()> {
        let from = options.from.unwrap_or(0);
        let answer = self
            .send(
                agent,
                &format!("/v1/rom/{}/file?path={}", id(game_id), id(path)),
                CallOptions {
                    signal: options.signal.clone(),
                    range_from: (from > 0).then_some(from),
                    ..Default::default()
                },
            )
            .await?;
        // Asking for the bytes after the end: the file is already complete.
        if answer.status == 416 && from > 0 {
            // Read to its end, so the connection can take the next file.
            let _ = answer.read(MAX_ERROR_BYTES).await;
            return Ok(());
        }
        if answer.status != 200 && answer.status != 206 {
            return Err(answer.into_error().await);
        }
        if options.strict_range == Some(true) && from > 0 && answer.status != 206 {
            return Err(anyhow!(t_main("mainStreaming.client.wholeFile", None)));
        }
        // A 200 to a ranged request is the whole file: start the destination over rather than append a copy.
        let append = from > 0 && answer.status == 206;
        save(answer, dest, append, options.on_bytes.as_deref()).await
    }

    /// POST one of the syncs' exchanges; None when the host refuses it (switched off there, or an older host).
    async fn exchange(&self, path: &str, options: CallOptions) -> anyhow::Result<Option<Value>> {
        unless_refused(self.call(path, options).await, &[403, 404])
    }
}

/// Write an answer's body to a file, reporting the bytes as they arrive.
async fn save(
    mut answer: Answer,
    dest: &Path,
    append: bool,
    on_bytes: Option<&(dyn Fn(u64) + Send + Sync)>,
) -> anyhow::Result<()> {
    let mut open = tokio::fs::OpenOptions::new();
    open.create(true);
    if append {
        open.append(true);
    } else {
        open.write(true).truncate(true);
    }
    let mut out = BufWriter::with_capacity(FILE_BUFFER_BYTES, open.open(dest).await?);
    let copied: anyhow::Result<()> = async {
        while let Some(chunk) = answer.chunk().await? {
            if let Some(report) = on_bytes {
                report(chunk.len() as u64);
                // The report may have asked to stop (more bytes than the file has).
                if answer.signal.as_ref().is_some_and(|s| s.is_cancelled()) {
                    return Err(AbortError.into());
                }
            }
            out.write_all(&chunk).await?;
        }
        Ok(())
    }
    .await;
    // Also after an error: a retry resumes from the bytes reported so far.
    let flushed = out.flush().await;
    copied?;
    flushed?;
    Ok(())
}

#[async_trait]
impl HostConnection for PinnedHostConnection {
    async fn info(&self) -> anyhow::Result<HostInfo> {
        typed(self.get("/v1/info").await?)
    }

    async fn library(&self) -> anyhow::Result<Vec<Value>> {
        Ok(self.library_at().await?.games)
    }

    async fn library_at(&self) -> anyhow::Result<LibraryAt> {
        let mut res = self.get("/v1/library").await?;
        if !res.is_object() {
            return Err(unreadable());
        }
        let games = match take_or_null(&mut res, "games") {
            Value::Null => Vec::new(),
            Value::Array(games) => games,
            // Not a list: an error, so the last offer is kept rather than emptied.
            _ => return Err(unreadable()),
        };
        Ok(LibraryAt {
            games,
            now: take(&mut res, "now"),
        })
    }

    async fn scan(&self) -> anyhow::Result<()> {
        self.call("/v1/scan", CallOptions::post(json!({}))).await?;
        Ok(())
    }

    async fn scan_running(&self) -> anyhow::Result<bool> {
        let res = self.get("/v1/scan").await?;
        Ok(res.get("running") == Some(&Value::Bool(true)))
    }

    async fn media(
        &self,
        game_id: &str,
        kind: MediaKindParam,
    ) -> anyhow::Result<Option<HostMedia>> {
        let agent = self.agent();
        let path = format!("/v1/media/{}/{}", id(game_id), id(&kind.to_string()));
        let answer = self.send(&agent, &path, CallOptions::default()).await?;
        if answer.status == 404 {
            return Ok(None);
        }
        if answer.status >= 400 {
            return Err(answer.into_error().await);
        }
        let type_ = answer
            .headers
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        Ok(Some(HostMedia {
            data: answer.read(MAX_MEDIA_BYTES).await?,
            type_,
        }))
    }

    async fn rom_files(&self, game_id: &str) -> anyhow::Result<RomFileList> {
        // ?with=ps3-hdd,textures,updates-dlc,ps3-installed: this PlayOut puts a PS3 game's updates and DLC in its own PS3 HDD, a
        // game's texture packs in its own texturepacks, and a Switch / Xbox 360 game's updates and DLC in its own
        // Updates and DLC, and lists the PS3 games installed in its PS3 HDD (an older host ignores what it does not know).
        let path = format!(
            "/v1/rom/{}/files?with=ps3-hdd,textures,updates-dlc,ps3-installed",
            id(game_id)
        );
        typed(self.get(&path).await?)
    }

    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()> {
        self.download(&self.agent(), game_id, path, dest, options)
            .await
    }

    fn download_session(&self) -> Option<Arc<dyn DownloadSession>> {
        Some(Arc::new(PinnedDownloadSession {
            agent: PinnedAgent::new(Some(&self.target.fingerprint), Some(SESSION_SOCKETS)),
            connection: self.clone(),
        }))
    }

    async fn prepare_stream(&self, game_id: &str) -> anyhow::Result<PreparedStream> {
        let options = CallOptions::post(json!({ "gameId": game_id }));
        let res = self.call("/v1/stream/prepare", options).await?;
        let (Some(app), Some(sunshine_port)) = (
            res.get("app").and_then(Value::as_str),
            res.get("sunshinePort")
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok()),
        ) else {
            return Err(unreadable());
        };
        Ok(PreparedStream {
            app: app.to_string(),
            sunshine_port,
            warning: res
                .get("warning")
                .and_then(Value::as_str)
                .filter(|w| !w.is_empty())
                .map(|w| js_slice_start(w, 300).to_string()),
        })
    }

    async fn stop_stream(&self) -> anyhow::Result<()> {
        self.call("/v1/stream/stop", CallOptions::post(json!({})))
            .await?;
        Ok(())
    }

    async fn stream_status(&self) -> anyhow::Result<StreamStatus> {
        let options = CallOptions {
            timeout_ms: Some(self.timeout_ms.min(STREAM_STATUS_TIMEOUT_MS)),
            ..Default::default()
        };
        let status = self.call("/v1/stream/status", options).await?;
        let last = status.get("lastError");
        let text = |field: &str| last.and_then(|e| e.get(field)).and_then(Value::as_str);
        typed(match (text("gameId"), text("message")) {
            (Some(game_id), Some(message)) => json!({
                "lastError": { "gameId": game_id, "message": js_slice_start(message, 500) }
            }),
            _ => json!({}),
        })
    }

    async fn logins(&self) -> anyhow::Result<Option<Value>> {
        // 403: sharing is off; 404: an older host.
        let res = unless_refused(self.get("/v1/logins").await, &[403, 404])?;
        Ok(res
            .and_then(|mut res| take(&mut res, "logins"))
            .filter(|logins| !logins.is_null()))
    }

    async fn igdb_login(&self, login: &Value) -> anyhow::Result<IgdbLoginAnswer> {
        match self
            .call("/v1/logins/igdb", CallOptions::post(login.clone()))
            .await
        {
            Ok(Value::Object(answer)) => Ok(IgdbLoginAnswer::Answer(answer)),
            Ok(_) => Ok(IgdbLoginAnswer::Answer(Map::new())),
            // 403: the host does not share logins; 404: an older host (or this PC is its host).
            Err(e) => match e.downcast_ref::<HostRequestError>().map(|e| e.status) {
                Some(403) => Ok(IgdbLoginAnswer::Off),
                Some(404) => Ok(IgdbLoginAnswer::Old),
                _ => Err(e),
            },
        }
    }

    async fn review_scores(
        &self,
        scores: &[Value],
        now: i64,
    ) -> anyhow::Result<Option<ReviewScoresAnswer>> {
        // 403 / 404: an older host (or this PC is its host).
        let options = CallOptions::post(json!({ "scores": scores, "now": now }));
        let res = self.exchange("/v1/review-scores", options).await?;
        Ok(res.map(|mut res| ReviewScoresAnswer {
            taken: take_or(&mut res, "taken", json!(0)),
            now: take(&mut res, "now"),
        }))
    }

    async fn steam_achievements(
        &self,
        body: &SteamAchievementsRequest,
    ) -> anyhow::Result<Option<SteamAchievementsAnswer>> {
        // 403 / 404: an older host (or this PC is its host).
        let options = CallOptions {
            timeout_ms: Some(self.timeout_ms.max(SLOW_CALL_TIMEOUT_MS)),
            ..CallOptions::post(serde_json::to_value(body)?)
        };
        let res = self.exchange("/v1/steam-achievements", options).await?;
        Ok(res.map(|mut res| SteamAchievementsAnswer {
            reads: take_or(&mut res, "reads", json!([])),
            up_to: take_or(&mut res, "upTo", json!(0)),
            steam_id64: take_or_null(&mut res, "steamId64"),
            taken: take_or(&mut res, "taken", json!(0)),
            now: take(&mut res, "now"),
        }))
    }

    async fn library_tabs(
        &self,
        doc: &Value,
        now: i64,
    ) -> anyhow::Result<Option<LibraryTabsAnswer>> {
        // 403: the host's sync is off; 404: an older host (or this PC is its host).
        let options = CallOptions::post(json!({ "doc": doc, "now": now }));
        let res = self.exchange("/v1/library-tabs", options).await?;
        Ok(res.map(|mut res| LibraryTabsAnswer {
            doc: take_or_null(&mut res, "doc"),
            now: take(&mut res, "now"),
        }))
    }

    async fn favorites(
        &self,
        entries: &[Value],
        now: i64,
    ) -> anyhow::Result<Option<FavoritesAnswer>> {
        // 403: the host's sync is off; 404: an older host (or this PC is its host).
        let options = CallOptions::post(json!({ "entries": entries, "now": now }));
        let res = self.exchange("/v1/favorites", options).await?;
        Ok(res.map(|mut res| FavoritesAnswer {
            entries: take_or_null(&mut res, "entries"),
            now: take(&mut res, "now"),
        }))
    }

    async fn playtime(&self, request: &PlaytimeRequest) -> anyhow::Result<Option<PlaytimeAnswer>> {
        // 403: the host's sync is off; 404: an older host (or this PC is its host).
        let options = CallOptions::post(serde_json::to_value(request)?);
        let res = self.exchange("/v1/playtime", options).await?;
        Ok(res.map(|mut res| PlaytimeAnswer {
            took: take(&mut res, "took"),
            sessions: take_or_null(&mut res, "sessions"),
            next: take_or_null(&mut res, "next"),
            more: take(&mut res, "more"),
            now: take(&mut res, "now"),
            recent: take(&mut res, "recent"),
        }))
    }

    async fn achievements(&self, game_id: &str) -> anyhow::Result<Option<Value>> {
        let options = CallOptions {
            max_bytes: Some(MAX_ACHIEVEMENTS_BODY_BYTES),
            // The host may read the list from Steam / RetroAchievements first.
            timeout_ms: Some(self.timeout_ms.max(SLOW_CALL_TIMEOUT_MS)),
            ..Default::default()
        };
        let path = format!("/v1/achievements/{}", id(game_id));
        // 404: an older host.
        let res = unless_refused(self.call(&path, options).await, &[404])?;
        Ok(res
            .and_then(|mut res| take(&mut res, "info"))
            .filter(|info| !info.is_null()))
    }

    async fn moonlight_pair(&self, pin: Option<&str>) -> anyhow::Result<MoonlightPairAnswer> {
        let body = match pin {
            Some(pin) => json!({ "pin": pin }),
            None => json!({}),
        };
        let options = CallOptions {
            timeout_ms: Some(MOONLIGHT_PAIR_TIMEOUT_MS),
            ..CallOptions::post(body)
        };
        typed(self.call("/v1/moonlight/pair", options).await?)
    }

    async fn unpair(&self) -> anyhow::Result<()> {
        self.call("/v1/unpair", CallOptions::post(json!({})))
            .await?;
        Ok(())
    }

    fn emulation(&self) -> Arc<dyn EmulationTransport> {
        Arc::new(PinnedEmulationTransport(self.clone()))
    }
}

/// [`HostConnection::download_session`]: a few kept-alive connections for many files.
struct PinnedDownloadSession {
    agent: Arc<PinnedAgent>,
    connection: PinnedHostConnection,
}

#[async_trait]
impl DownloadSession for PinnedDownloadSession {
    async fn download_file(
        &self,
        game_id: &str,
        path: &str,
        dest: &Path,
        options: DownloadOptions,
    ) -> anyhow::Result<()> {
        if self.agent.destroyed.is_cancelled() {
            return Err(session_closed());
        }
        self.connection
            .download(&self.agent, game_id, path, dest, options)
            .await
    }

    fn connections_opened(&self) -> usize {
        self.agent.opened.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.agent.destroy();
    }
}

/// The Emulation folder sync over one host's connection.
struct PinnedEmulationTransport(PinnedHostConnection);

#[async_trait]
impl EmulationTransport for PinnedEmulationTransport {
    async fn manifest(
        &self,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<EmulationManifest> {
        // A large folder takes the host a while to hash the first time.
        let options = CallOptions {
            timeout_ms: Some(EMULATION_MANIFEST_TIMEOUT_MS),
            signal: signal.cloned(),
            ..Default::default()
        };
        typed(self.0.call("/v1/emulation/manifest", options).await?)
    }

    async fn download(
        &self,
        path: &str,
        dest: &Path,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let agent = self.0.agent();
        let options = CallOptions {
            signal: signal.cloned(),
            ..Default::default()
        };
        let path = format!("/v1/emulation/file?path={}", id(path));
        let answer = self.0.send(&agent, &path, options).await?;
        if answer.status != 200 {
            return Err(answer.into_error().await);
        }
        save(answer, dest, false, None).await
    }

    async fn upload_chunk(
        &self,
        upload_id: &str,
        offset: u64,
        total: u64,
        data: &[u8],
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        let path = format!(
            "/v1/emulation/upload?id={}&offset={offset}&total={total}",
            id(upload_id)
        );
        let options = CallOptions {
            method: Method::PUT,
            raw: Some(Bytes::copy_from_slice(data)),
            signal: signal.cloned(),
            ..Default::default()
        };
        self.0.call(&path, options).await?;
        Ok(())
    }

    async fn commit(
        &self,
        commit: &EmulationCommit,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        // The host checks the whole file before it takes it.
        let options = CallOptions {
            timeout_ms: Some(EMULATION_MANIFEST_TIMEOUT_MS),
            signal: signal.cloned(),
            ..CallOptions::post(serde_json::to_value(commit)?)
        };
        self.0.call("/v1/emulation/commit", options).await?;
        Ok(())
    }

    async fn remove(
        &self,
        request: &EmulationDelete,
        signal: Option<&CancellationToken>,
    ) -> anyhow::Result<()> {
        // The host checks the file before it moves it to its backups (another drive, maybe).
        let options = CallOptions {
            timeout_ms: Some(EMULATION_MANIFEST_TIMEOUT_MS),
            signal: signal.cloned(),
            ..CallOptions::post(serde_json::to_value(request)?)
        };
        self.0.call("/v1/emulation/delete", options).await?;
        Ok(())
    }
}
