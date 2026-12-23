// Port of src/main/streaming/host-body-cap.test.ts.
//
// A request body over its cap, sent by a raw TLS caller that decides itself when each part goes out. The refusal (413)
// must reach a caller that is still sending: answered too early, the connection is closed under it and it sees a
// broken connection instead (the reset the 413 tests in host_channel_tests.rs hit now and then).

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::bail;
use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{Notify, OnceCell};
use tokio::task::JoinHandle;
use tokio_rustls::client::TlsStream;

use super::emulation_sync::types::{EmulationCommit, EmulationDelete, EmulationManifest};
use super::host_client::unpinned_tls;
use super::host_server::{
    create_host_server, discard_limit, ClientRecord, EmulationUpload, HostHandlers, HostInfo,
    HostServer, HostServerDeps, MediaKindParam, MediaResult, MoonlightPairAnswer, OptionalHandler,
    PairError, PairRequest, PairResult, PrepareResult, RequestContext, RomFileList,
    RomFilesOptions, ScanStatus, StreamStatus, DISCARD_MAX_BYTES, MAX_BODY_BYTES,
};
use super::tls::{ensure_host_certificate, HostCertificate};
use crate::logger::create_logger;

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;

/// One host certificate for every test of this module and of host_channel_tests.rs that needs just any (making one
/// takes a while).
pub(super) async fn any_certificate() -> HostCertificate {
    static CERTIFICATE: OnceCell<HostCertificate> = OnceCell::const_new();
    CERTIFICATE
        .get_or_init(|| async {
            let dir = tempfile::Builder::new()
                .prefix("playout-body-cap-")
                .tempdir()
                .unwrap();
            ensure_host_certificate(dir.path()).await.unwrap()
        })
        .await
        .clone()
}

/// A host with only the routes open before authentication (/v1/info and /v1/pair, which refuses every proof): nothing
/// else is offered, as a PlayOut from before the syncs.
#[derive(Default)]
pub(super) struct BareHandlers {
    pub(super) fingerprint: String,
    pub(super) pair_calls: AtomicUsize,
}

#[async_trait]
impl HostHandlers for BareHandlers {
    fn has(&self, _handler: OptionalHandler) -> bool {
        false
    }

    fn info(&self) -> HostInfo {
        HostInfo {
            id: "host-1".into(),
            name: "PC".into(),
            version: "1".into(),
            fingerprint: self.fingerprint.clone(),
            external_ip: None,
        }
    }

    async fn pair(&self, _request: PairRequest) -> anyhow::Result<PairResult> {
        self.pair_calls.fetch_add(1, Ordering::SeqCst);
        Ok(PairResult::Failed {
            error: PairError::NotPairing,
        })
    }

    async fn library(&self, _ctx: &RequestContext) -> anyhow::Result<Vec<Value>> {
        bail!("not used")
    }

    async fn scan(&self, _ctx: &RequestContext) -> anyhow::Result<()> {
        bail!("not used")
    }

    async fn scan_status(&self, _ctx: &RequestContext) -> anyhow::Result<ScanStatus> {
        bail!("not used")
    }

    async fn media(
        &self,
        _ctx: &RequestContext,
        _game_id: &str,
        _kind: MediaKindParam,
    ) -> anyhow::Result<Option<MediaResult>> {
        bail!("not used")
    }

    async fn rom_files(
        &self,
        _ctx: &RequestContext,
        _game_id: &str,
        _options: RomFilesOptions,
    ) -> anyhow::Result<Option<RomFileList>> {
        bail!("not used")
    }

    async fn rom_file(
        &self,
        _ctx: &RequestContext,
        _game_id: &str,
        _path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        bail!("not used")
    }

    async fn prepare_stream(
        &self,
        _ctx: &RequestContext,
        _game_id: &str,
    ) -> anyhow::Result<PrepareResult> {
        bail!("not used")
    }

    async fn stop_stream(&self, _ctx: &RequestContext) -> anyhow::Result<()> {
        bail!("not used")
    }

    async fn stream_status(&self, _ctx: &RequestContext) -> anyhow::Result<StreamStatus> {
        bail!("not used")
    }

    fn logins(&self, _ctx: &RequestContext) -> anyhow::Result<Option<Value>> {
        bail!("not used")
    }

    async fn moonlight_pair(
        &self,
        _ctx: &RequestContext,
        _pin: Option<&str>,
    ) -> anyhow::Result<MoonlightPairAnswer> {
        bail!("not used")
    }

    async fn unpair(&self, _ctx: &RequestContext) -> anyhow::Result<()> {
        bail!("not used")
    }

    async fn emulation_manifest(&self, _ctx: &RequestContext) -> anyhow::Result<EmulationManifest> {
        bail!("not used")
    }

    async fn emulation_file(
        &self,
        _ctx: &RequestContext,
        _path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        bail!("not used")
    }

    async fn emulation_upload(
        &self,
        _ctx: &RequestContext,
        _upload: EmulationUpload,
    ) -> anyhow::Result<()> {
        bail!("not used")
    }

    async fn emulation_commit(
        &self,
        _ctx: &RequestContext,
        _commit: EmulationCommit,
    ) -> anyhow::Result<()> {
        bail!("not used")
    }

    async fn emulation_delete(
        &self,
        _ctx: &RequestContext,
        _request: EmulationDelete,
    ) -> anyhow::Result<()> {
        bail!("not used")
    }
}

/// A listening host with only [`BareHandlers`], whose `auth` answers `client` to every token.
pub(super) async fn bare_host(
    client: Option<ClientRecord>,
) -> (Arc<dyn HostServer>, Arc<BareHandlers>, HostCertificate) {
    let cert = any_certificate().await;
    let handlers = Arc::new(BareHandlers {
        fingerprint: cert.fingerprint.clone(),
        ..Default::default()
    });
    let server = create_host_server(HostServerDeps {
        tls: (&cert).into(),
        port: 0,
        host: Some("127.0.0.1".into()),
        log: create_logger("host-body-cap"),
        auth: Arc::new(move |_token: &str| client.clone()),
        handlers: handlers.clone(),
        now: None,
    });
    server.listen().await.unwrap();
    (server, handlers, cert)
}

pub(super) struct Answer {
    pub(super) status: u16,
    headers: IndexMap<String, String>,
    body: String,
}

impl Answer {
    pub(super) fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }

    fn connection(&self) -> Option<&str> {
        self.headers.get("connection").map(String::as_str)
    }
}

/// What a caller has received so far.
#[derive(Default)]
struct Received {
    buffer: Vec<u8>,
    error: Option<String>,
    over: bool,
}

pub(super) struct Caller {
    received: Arc<Mutex<Received>>,
    changed: Arc<Notify>,
    write: WriteHalf<TlsStream<TcpStream>>,
    reader: JoinHandle<()>,
}

async fn read_all(
    mut read: ReadHalf<TlsStream<TcpStream>>,
    received: Arc<Mutex<Received>>,
    changed: Arc<Notify>,
) {
    let mut chunk = vec![0; 16 * KIB];
    loop {
        let got = read.read(&mut chunk).await;
        let mut state = received.lock();
        match got {
            // A host that closes without a TLS close_notify has closed all the same (Node sees a plain end too).
            Ok(0) => state.over = true,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => state.over = true,
            Ok(n) => state.buffer.extend_from_slice(&chunk[..n]),
            Err(e) => {
                state.error = Some(e.to_string());
                state.over = true;
            }
        }
        let over = state.over;
        drop(state);
        changed.notify_one();
        if over {
            return;
        }
    }
}

impl Caller {
    pub(super) async fn open(port: u16) -> Caller {
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let tls = unpinned_tls(tcp).await.unwrap();
        let (read, write) = tokio::io::split(tls);
        let received = Arc::new(Mutex::new(Received::default()));
        let changed = Arc::new(Notify::new());
        let reader = tokio::spawn(read_all(read, received.clone(), changed.clone()));
        Caller {
            received,
            changed,
            write,
            reader,
        }
    }

    /// Bytes received and not yet taken by answer().
    fn pending(&self) -> usize {
        self.received.lock().buffer.len()
    }

    fn assert_no_errors(&self) {
        assert_eq!(self.received.lock().error, None);
    }

    pub(super) async fn write(&mut self, data: impl AsRef<[u8]>) {
        self.write.write_all(data.as_ref()).await.unwrap();
        self.write.flush().await.unwrap();
    }

    fn take(&self) -> Option<Answer> {
        let buffer = &mut self.received.lock().buffer;
        let end = buffer.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()?
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())?;
        let headers: IndexMap<String, String> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_lowercase(), value.trim().to_string()))
            .collect();
        let length = headers
            .get("content-length")
            .map_or(0, |v| v.parse::<usize>().unwrap());
        let body_at = end + 4;
        if buffer.len() < body_at + length {
            return None;
        }
        let body = String::from_utf8_lossy(&buffer[body_at..body_at + length]).into_owned();
        buffer.drain(..body_at + length);
        Some(Answer {
            status,
            headers,
            body,
        })
    }

    /// The next complete answer; panics when the connection ends or breaks first.
    pub(super) async fn answer(&self) -> Answer {
        let wait = async {
            loop {
                if let Some(got) = self.take() {
                    return got;
                }
                {
                    let state = self.received.lock();
                    if let Some(error) = &state.error {
                        panic!("{error}");
                    }
                    assert!(!state.over, "the connection closed without an answer");
                }
                self.changed.notified().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .expect("no answer came")
    }

    /// Resolves once the host has closed the connection.
    async fn closed(&mut self) {
        tokio::time::timeout(Duration::from_secs(30), &mut self.reader)
            .await
            .expect("the host did not close the connection")
            .unwrap();
    }

    /// Go away without a word (`socket.destroy()`).
    pub(super) fn destroy(self) {
        self.reader.abort();
    }
}

fn head(method: &str, path: &str, extra: &[String]) -> String {
    let mut lines = vec![format!("{method} {path} HTTP/1.1"), "Host: host".into()];
    lines.extend(extra.iter().cloned());
    lines.extend([String::new(), String::new()]);
    lines.join("\r\n")
}

fn content_length(size: usize) -> String {
    format!("Content-Length: {size}")
}

/// One chunk of a body sent with Transfer-Encoding: chunked.
fn piece(size: usize) -> Vec<u8> {
    let mut out = format!("{size:x}\r\n").into_bytes();
    out.resize(out.len() + size, b'x');
    out.extend_from_slice(b"\r\n");
    out
}

async fn pause(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// The error lines logged on this thread.
#[derive(Clone, Default)]
struct Errors(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Errors {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::ERROR && metadata.target().starts_with("playout")
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().push(message.0);
    }
}

/// A host, a caller connected to it, and the pairings the host was asked for.
async fn open() -> (Arc<dyn HostServer>, Caller, Arc<BareHandlers>) {
    let (server, handlers, _) = bare_host(None).await;
    let caller = Caller::open(server.port()).await;
    (server, caller, handlers)
}

fn pairs(handlers: &BareHandlers) -> usize {
    handlers.pair_calls.load(Ordering::SeqCst)
}

#[test]
fn discard_limit_is_a_few_times_the_cap_plus_a_margin_and_never_above_discard_max_bytes() {
    assert_eq!(DISCARD_MAX_BYTES, 8 * MIB);
    assert_eq!(discard_limit(0), MIB);
    assert_eq!(discard_limit(MAX_BODY_BYTES), MIB + MIB / 4);
    assert_eq!(discard_limit(512 * KIB), 3 * MIB);
    assert_eq!(discard_limit(2 * MIB), 8 * MIB);
    assert_eq!(discard_limit(64 * MIB), 8 * MIB);
}

#[test]
fn discard_limit_is_above_every_cap_it_is_used_with() {
    for cap in [1, MAX_BODY_BYTES, 260 * KIB, 512 * KIB, 2 * MIB] {
        assert!(discard_limit(cap) > cap);
    }
}

#[tokio::test]
async fn is_answered_413_only_once_the_caller_has_sent_it_all_as_the_app_sends_it_connection_close()
{
    let (server, mut caller, handlers) = open().await;
    let size = 200 * KIB;
    let half = "x".repeat(size / 2);
    let start = head(
        "POST",
        "/v1/pair",
        &[content_length(size), "Connection: close".into()],
    );
    caller.write(start + &half).await;
    // The caller is in the middle of its body. An answer now would be followed by the host closing the connection,
    // and the second half would then be written into a closed connection (a reset).
    pause(300).await;
    assert_eq!(caller.pending(), 0);
    caller.assert_no_errors();
    caller.write(&half).await;
    let answer = caller.answer().await;
    assert_eq!(answer.status, 413);
    assert_eq!(answer.json(), json!({ "error": "too-large" }));
    caller.closed().await;
    caller.assert_no_errors();
    assert_eq!(pairs(&handlers), 0);
    server.close().await;
}

#[tokio::test]
async fn leaves_a_keep_alive_connection_usable_after_the_refusal() {
    let (server, mut caller, _) = open().await;
    let size = 200 * KIB;
    let half = "x".repeat(size / 2);
    caller
        .write(head("POST", "/v1/pair", &[content_length(size)]) + &half)
        .await;
    pause(100).await;
    assert_eq!(caller.pending(), 0);
    caller.write(&half).await;
    let refused = caller.answer().await;
    assert_eq!(refused.status, 413);
    assert_ne!(refused.connection(), Some("close"));
    caller.write(head("GET", "/v1/info", &[])).await;
    let info = caller.answer().await;
    assert_eq!(info.status, 200);
    assert_eq!(info.json()["id"], "host-1");
    caller.assert_no_errors();
    caller.destroy();
    server.close().await;
}

#[tokio::test]
async fn accepts_a_body_of_exactly_the_cap_and_refuses_one_byte_more() {
    let (server, mut caller, handlers) = open().await;
    let body = |pad: &str| {
        json!({ "clientId": "c", "clientName": "n", "proof": "p", "pad": pad }).to_string()
    };
    let padded = body(&"x".repeat(MAX_BODY_BYTES - body("").len()));
    assert_eq!(padded.len(), MAX_BODY_BYTES);
    caller
        .write(head("POST", "/v1/pair", &[content_length(MAX_BODY_BYTES)]) + &padded)
        .await;
    // The stub pair handler refuses every proof: a 403 shows the body got through to it.
    assert_eq!(caller.answer().await.status, 403);
    assert_eq!(pairs(&handlers), 1);

    let start = head("POST", "/v1/pair", &[content_length(MAX_BODY_BYTES + 1)]);
    caller.write(start + &padded + " ").await;
    assert_eq!(caller.answer().await.status, 413);
    assert_eq!(pairs(&handlers), 1);
    caller.assert_no_errors();
    caller.destroy();
    server.close().await;
}

#[tokio::test]
async fn refuses_a_chunked_body_no_declared_length_over_the_cap_and_keeps_the_connection() {
    let (server, mut caller, _) = open().await;
    let chunked = ["Transfer-Encoding: chunked".to_string()];
    caller.write(head("POST", "/v1/pair", &chunked)).await;
    for _ in 0..4 {
        caller.write(piece(50 * KIB)).await;
    }
    pause(100).await;
    assert_eq!(caller.pending(), 0);
    caller.write("0\r\n\r\n").await;
    let refused = caller.answer().await;
    assert_eq!(refused.status, 413);
    assert_ne!(refused.connection(), Some("close"));
    caller.write(head("GET", "/v1/info", &[])).await;
    assert_eq!(caller.answer().await.status, 200);
    caller.assert_no_errors();
    caller.destroy();
    server.close().await;
}

#[tokio::test]
async fn refuses_a_declared_length_far_past_the_discard_limit_at_once_and_closes_the_connection() {
    let (server, mut caller, handlers) = open().await;
    // Only the headers go out: the host must not wait for 50 MiB, nor go on reading them after its answer.
    caller
        .write(head("POST", "/v1/pair", &[content_length(50 * MIB)]))
        .await;
    let refused = caller.answer().await;
    assert_eq!(refused.status, 413);
    assert_eq!(refused.connection(), Some("close"));
    caller.closed().await;
    caller.assert_no_errors();
    assert_eq!(pairs(&handlers), 0);
    server.close().await;
}

#[tokio::test]
async fn stops_reading_a_chunked_body_at_the_discard_limit_answers_413_and_closes_the_connection() {
    let (server, mut caller, _) = open().await;
    let limit = discard_limit(MAX_BODY_BYTES);
    let chunked = ["Transfer-Encoding: chunked".to_string()];
    caller.write(head("POST", "/v1/pair", &chunked)).await;
    for _ in (0..limit).step_by(64 * KIB) {
        caller.write(piece(64 * KIB)).await;
    }
    // Exactly at the limit: still being read, nothing answered.
    pause(200).await;
    assert_eq!(caller.pending(), 0);
    // One small piece more passes the limit; the body is not ended, and no end is waited for.
    caller.write(piece(KIB)).await;
    let refused = caller.answer().await;
    assert_eq!(refused.status, 413);
    assert_eq!(refused.connection(), Some("close"));
    caller.closed().await;
    caller.assert_no_errors();
    server.close().await;
}

#[tokio::test]
async fn stays_quiet_when_the_caller_goes_away_while_its_body_is_being_thrown_away() {
    // The test's runtime is this one thread, so the host's lines are captured too.
    let errors = Errors::default();
    let (server, mut caller, handlers) = open().await;
    let _capture = tracing::subscriber::set_default(errors.clone());
    let start = head("POST", "/v1/pair", &[content_length(300 * KIB)]);
    caller.write(start + &"x".repeat(100 * KIB)).await;
    pause(100).await;
    caller.destroy();
    // The host is still there, and has had the time to notice the caller left.
    let mut next = Caller::open(server.port()).await;
    pause(100).await;
    next.write(head("GET", "/v1/info", &[])).await;
    assert_eq!(next.answer().await.status, 200);
    next.destroy();
    assert_eq!(*errors.0.lock(), Vec::<String>::new());
    assert_eq!(pairs(&handlers), 0);
    server.close().await;
}
