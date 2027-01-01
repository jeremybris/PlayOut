// Port of src/main/streaming/host-channel.test.ts.
//
// A real host server and client over TLS on localhost: pairing with the PIN proof, the lockout, certificate pinning,
// authenticated routes and ranged ROM downloads.
//
// PORT-NOTE: the TS tests shared two hosts and the token of the first pairing. Each test starts its own host here (a
// tokio runtime lasts one test) and those that need a token pair first, with the PIN, as the TS did.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::join_all;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::emulation_sync::types::{EmulationCommit, EmulationDelete, EmulationManifest};
use super::emulation_sync::SyncRefused;
use super::host_body_cap_tests::{any_certificate, bare_host, Caller};
use super::host_client::{
    create_host_client, parse_json, CertificateMismatchError, ConnectOptions, DownloadOptions,
    HostClient, HostClientDeps, HostConnection, HostMedia, HostRequestError, IgdbLoginAnswer,
    PairResponse, PinnedHostClient, PlaytimeRequest,
};
use super::host_server::{
    create_host_server, ClientRecord, EmulationUpload, FavoritesAnswer, HostHandlers, HostInfo,
    HostServer, HostServerDeps, LibraryTabsAnswer, MediaKindParam, MediaResult,
    MoonlightPairAnswer, PairError, PairRequest, PairResult, PlaytimeAnswer, PrepareError,
    PrepareResult, RequestContext, ReviewScoresAnswer, RomFile, RomFileList, RomFilesOptions,
    ScanStatus, StreamLastError, StreamStatus, MAX_CONNECTIONS_PER_ADDRESS, RECENT_SEND_MS,
};
use super::pairing::{
    create_pin_pairing, hash_token, new_token, PinPairing, PinPairingOptions, PinVerifyResult,
};
use super::tls::{ensure_host_certificate, HostCertificate};
use crate::logger::Logger;

const ROM: &str = "rom:snes/Mario World";
const ROM_PATH: &str = "snes/Mario World.sfc";
const PNG: [u8; 4] = [0x89, 0x50, 0x4e, 0x47];

/// What a handler answers.
enum Reply<T> {
    /// Nothing: sharing or the sync is off.
    Off,
    Answer(T),
    /// A SyncRefused with this status and code.
    Refused(u16, &'static str),
    /// Any other error.
    Fails,
}

impl<T: Clone> Reply<T> {
    fn get(&self) -> anyhow::Result<Option<T>> {
        match self {
            Reply::Off => Ok(None),
            Reply::Answer(answer) => Ok(Some(answer.clone())),
            Reply::Refused(status, code) => Err(SyncRefused::new(*status, code, None).into()),
            Reply::Fails => Err(anyhow!("boom")),
        }
    }
}

fn off<T>() -> Mutex<Reply<T>> {
    Mutex::new(Reply::Off)
}

struct StoredClient {
    record: ClientRecord,
    hash: String,
}

struct TestHandlers {
    cert: HostCertificate,
    pairing: PinPairing,
    clients: Arc<Mutex<HashMap<String, StoredClient>>>,
    rom_path: PathBuf,
    /// The options of each rom_files call.
    rom_options: Mutex<Vec<RomFilesOptions>>,
    /// Launch failures per client id, as /v1/stream/status reports them (once).
    launch_errors: Mutex<HashMap<String, StreamLastError>>,
    logins: Mutex<Reply<Value>>,
    igdb_login: Mutex<Reply<Value>>,
    review_scores: Mutex<Reply<ReviewScoresAnswer>>,
    tabs: Mutex<Reply<LibraryTabsAnswer>>,
    favorites: Mutex<Reply<FavoritesAnswer>>,
    playtime: Mutex<Reply<PlaytimeAnswer>>,
    achievements: Mutex<Reply<Value>>,
    /// The caller and the body (the game id for achievements, null for logins) of each call to one of the above.
    calls: Mutex<Vec<(String, Value)>>,
}

impl TestHandlers {
    fn called(&self, ctx: &RequestContext, body: &Value) {
        self.calls
            .lock()
            .push((ctx.client.id.clone(), body.clone()));
    }
}

#[async_trait]
impl HostHandlers for TestHandlers {
    fn info(&self) -> HostInfo {
        HostInfo {
            id: "host-1".into(),
            name: "Living Room PC".into(),
            version: "0.1.48".into(),
            fingerprint: self.cert.fingerprint.clone(),
            external_ip: None,
        }
    }

    async fn pair(&self, request: PairRequest) -> anyhow::Result<PairResult> {
        let PairRequest {
            client_id,
            client_name,
            proof,
            address,
        } = request;
        let fingerprint = &self.cert.fingerprint;
        let result = self
            .pairing
            .verify(&proof, fingerprint, &client_id, Some(address.as_str()));
        let error = match result {
            PinVerifyResult::Ok => None,
            PinVerifyResult::Wrong => Some(PairError::WrongPin),
            PinVerifyResult::Expired => Some(PairError::Expired),
            PinVerifyResult::Locked => Some(PairError::Locked),
            PinVerifyResult::None => Some(PairError::NotPairing),
        };
        if let Some(error) = error {
            return Ok(PairResult::Failed { error });
        }
        let token = new_token();
        let client = StoredClient {
            record: ClientRecord {
                id: client_id.clone(),
                name: client_name,
            },
            hash: hash_token(&token),
        };
        self.clients.lock().insert(client_id, client);
        Ok(PairResult::Ok {
            host_id: "host-1".into(),
            host_name: "Living Room PC".into(),
            token,
            external_ip: None,
        })
    }

    async fn library(&self, _ctx: &RequestContext) -> anyhow::Result<Vec<Value>> {
        Ok(vec![json!({ "id": "steam:1", "title": "Portal" })])
    }

    async fn scan(&self, _ctx: &RequestContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn scan_status(&self, _ctx: &RequestContext) -> anyhow::Result<ScanStatus> {
        Ok(ScanStatus { running: false })
    }

    async fn media(
        &self,
        _ctx: &RequestContext,
        game_id: &str,
        kind: MediaKindParam,
    ) -> anyhow::Result<Option<MediaResult>> {
        let found = game_id == "steam:1" && kind == MediaKindParam::Cover;
        Ok(found.then(|| MediaResult::Data {
            data: PNG.to_vec(),
            mime: "image/png".into(),
        }))
    }

    async fn rom_files(
        &self,
        _ctx: &RequestContext,
        game_id: &str,
        options: RomFilesOptions,
    ) -> anyhow::Result<Option<RomFileList>> {
        self.rom_options.lock().push(options);
        Ok((game_id == ROM).then(rom_list))
    }

    async fn rom_file(
        &self,
        _ctx: &RequestContext,
        game_id: &str,
        path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        Ok((game_id == ROM && path == ROM_PATH).then(|| self.rom_path.clone()))
    }

    async fn prepare_stream(
        &self,
        _ctx: &RequestContext,
        game_id: &str,
    ) -> anyhow::Result<PrepareResult> {
        Ok(if game_id == "steam:1" {
            PrepareResult::Ok {
                sunshine_port: 47989,
                warning: None,
            }
        } else {
            PrepareResult::Failed {
                error: PrepareError::NotInstalled,
                message: "Not installed on this PC".into(),
            }
        })
    }

    async fn stop_stream(&self, _ctx: &RequestContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn stream_status(&self, ctx: &RequestContext) -> anyhow::Result<StreamStatus> {
        Ok(StreamStatus {
            last_error: self.launch_errors.lock().remove(&ctx.client.id),
        })
    }

    fn logins(&self, ctx: &RequestContext) -> anyhow::Result<Option<Value>> {
        self.called(ctx, &Value::Null);
        self.logins.lock().get()
    }

    async fn igdb_login(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<Value>> {
        self.called(ctx, body);
        self.igdb_login.lock().get()
    }

    fn review_scores(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<ReviewScoresAnswer>> {
        self.called(ctx, body);
        self.review_scores.lock().get()
    }

    fn library_tabs(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<LibraryTabsAnswer>> {
        self.called(ctx, body);
        self.tabs.lock().get()
    }

    fn favorites(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<FavoritesAnswer>> {
        self.called(ctx, body);
        self.favorites.lock().get()
    }

    fn playtime(
        &self,
        ctx: &RequestContext,
        body: &Value,
    ) -> anyhow::Result<Option<PlaytimeAnswer>> {
        self.called(ctx, body);
        self.playtime.lock().get()
    }

    async fn achievements(
        &self,
        ctx: &RequestContext,
        game_id: &str,
    ) -> anyhow::Result<Option<Value>> {
        self.called(ctx, &json!(game_id));
        self.achievements.lock().get()
    }

    async fn moonlight_pair(
        &self,
        _ctx: &RequestContext,
        pin: Option<&str>,
    ) -> anyhow::Result<MoonlightPairAnswer> {
        Ok(MoonlightPairAnswer {
            ok: pin == self.pairing.last_pin().as_deref(),
            error: None,
        })
    }

    async fn unpair(&self, ctx: &RequestContext) -> anyhow::Result<()> {
        self.clients.lock().remove(&ctx.client.id);
        Ok(())
    }

    async fn emulation_manifest(&self, _ctx: &RequestContext) -> anyhow::Result<EmulationManifest> {
        Ok(EmulationManifest {
            root: "R".into(),
            folder_id: "f".into(),
            now: 0.0,
            files: vec![],
            unsettled: vec![],
            linked: vec![],
            excluded: vec![],
        })
    }

    async fn emulation_file(
        &self,
        _ctx: &RequestContext,
        _path: &str,
    ) -> anyhow::Result<Option<PathBuf>> {
        Ok(None)
    }

    async fn emulation_upload(
        &self,
        _ctx: &RequestContext,
        _upload: EmulationUpload,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn emulation_commit(
        &self,
        _ctx: &RequestContext,
        _commit: EmulationCommit,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn emulation_delete(
        &self,
        _ctx: &RequestContext,
        _request: EmulationDelete,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

fn rom_list() -> RomFileList {
    RomFileList {
        files: vec![RomFile {
            path: ROM_PATH.into(),
            size: 4096,
            mtime_ms: None,
        }],
        total_bytes: 4096,
    }
}

struct Host {
    server: Arc<dyn HostServer>,
    handlers: Arc<TestHandlers>,
    clock: Arc<AtomicI64>,
    /// How many tokens `auth` was asked about.
    auth_calls: Arc<AtomicUsize>,
    dir: TempDir,
}

fn client() -> PinnedHostClient {
    create_host_client(HostClientDeps {
        timeout_ms: Some(5000),
    })
}

async fn start_host_with(cert: HostCertificate) -> Host {
    let dir = tempfile::Builder::new()
        .prefix("playout-channel-")
        .tempdir()
        .unwrap();
    let rom_path = dir.path().join("mario.sfc");
    let rom: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
    std::fs::write(&rom_path, rom).unwrap();
    let clock = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp_millis()));
    let now: Arc<dyn Fn() -> i64 + Send + Sync> = {
        let clock = clock.clone();
        Arc::new(move || clock.load(Ordering::SeqCst))
    };
    let clients: Arc<Mutex<HashMap<String, StoredClient>>> = Arc::default();
    let auth_calls = Arc::new(AtomicUsize::new(0));
    let handlers = Arc::new(TestHandlers {
        cert: cert.clone(),
        pairing: create_pin_pairing(PinPairingOptions {
            now: Some(now.clone()),
            ..Default::default()
        }),
        clients: clients.clone(),
        rom_path,
        rom_options: Mutex::default(),
        launch_errors: Mutex::default(),
        logins: off(),
        igdb_login: off(),
        review_scores: off(),
        tabs: off(),
        favorites: off(),
        playtime: off(),
        achievements: off(),
        calls: Mutex::default(),
    });
    let asked = auth_calls.clone();
    let server = create_host_server(HostServerDeps {
        tls: (&cert).into(),
        port: 0,
        host: Some("127.0.0.1".into()),
        log: Logger::silent(),
        auth: Arc::new(move |token: &str| {
            asked.fetch_add(1, Ordering::SeqCst);
            let hash = hash_token(token);
            let clients = clients.lock();
            let known = clients.values().find(|c| c.hash == hash);
            known.map(|c| c.record.clone())
        }),
        handlers: handlers.clone(),
        now: Some(now),
    });
    server.listen().await.unwrap();
    Host {
        server,
        handlers,
        clock,
        auth_calls,
        dir,
    }
}

async fn start_host() -> Host {
    start_host_with(any_certificate().await).await
}

/// A host with a certificate of its own.
async fn start_other_host() -> Host {
    static CERTIFICATE: OnceCell<HostCertificate> = OnceCell::const_new();
    let cert = CERTIFICATE
        .get_or_init(|| async {
            let dir = tempfile::tempdir().unwrap();
            ensure_host_certificate(dir.path()).await.unwrap()
        })
        .await;
    start_host_with(cert.clone()).await
}

impl Host {
    fn fingerprint(&self) -> &str {
        &self.handlers.cert.fingerprint
    }

    fn port(&self) -> u16 {
        self.server.port()
    }

    async fn pair(&self, pin: &str, client_id: &str, name: &str) -> anyhow::Result<PairResponse> {
        client()
            .pair("127.0.0.1", self.port(), pin, client_id, name)
            .await
    }

    /// Pairs 'client-1' with the PIN; its token.
    async fn paired(&self) -> String {
        let pin = self.handlers.pairing.start().unwrap().pin;
        self.pair(&pin, "client-1", "Bedroom PC")
            .await
            .unwrap()
            .token
    }

    fn connect(&self, token: &str) -> Arc<dyn HostConnection> {
        connect_to(self.port(), self.fingerprint(), token)
    }

    /// Pairs 'client-1' and connects as it.
    async fn paired_connection(&self) -> Arc<dyn HostConnection> {
        let token = self.paired().await;
        self.connect(&token)
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.handlers.calls.lock().clone()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn rom(&self) -> Vec<u8> {
        std::fs::read(&self.handlers.rom_path).unwrap()
    }
}

fn connect_to(port: u16, fingerprint: &str, token: &str) -> Arc<dyn HostConnection> {
    client().connect(ConnectOptions {
        address: "127.0.0.1".into(),
        port,
        fingerprint: fingerprint.into(),
        token: token.into(),
    })
}

/// A connection to a PlayOut that has none of the syncs.
async fn older_host() -> (Arc<dyn HostServer>, Arc<dyn HostConnection>) {
    let (server, _, cert) = bare_host(Some(ClientRecord {
        id: "client-1".into(),
        name: "Desk".into(),
    }))
    .await;
    let conn = connect_to(server.port(), &cert.fingerprint, &new_token());
    (server, conn)
}

/// The status and code of a refusal.
fn refusal<T>(result: anyhow::Result<T>) -> (u16, String) {
    let Err(err) = result else {
        panic!("the host did not refuse");
    };
    match err.downcast_ref::<HostRequestError>() {
        Some(e) => (e.status, e.code.clone()),
        None => panic!("not the host's refusal: {err:#}"),
    }
}

fn refused(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

fn is_mismatch<T>(result: anyhow::Result<T>) -> bool {
    result.is_err_and(|e| e.downcast_ref::<CertificateMismatchError>().is_some())
}

/// A plain request without pinning, for the error shapes: a GET, or a POST of `body`.
async fn fetch_raw(
    port: u16,
    path: &str,
    body: Option<&str>,
    authorization: Option<&str>,
) -> (u16, Value) {
    let mut request = match body {
        Some(body) => format!(
            "POST {path} HTTP/1.1\r\nHost: host\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ),
        None => format!("GET {path} HTTP/1.1\r\nHost: host\r\n"),
    };
    if let Some(authorization) = authorization {
        request += &format!("Authorization: {authorization}\r\n");
    }
    request += "Connection: close\r\n\r\n";
    request += body.unwrap_or_default();
    let mut caller = Caller::open(port).await;
    caller.write(request).await;
    let answer = caller.answer().await;
    caller.destroy();
    (answer.status, answer.json())
}

fn unauthorized() -> (u16, Value) {
    (401, json!({ "error": "unauthorized" }))
}

#[tokio::test]
async fn probes_the_host_and_sees_its_certificate() {
    let host = start_host().await;
    let seen = client().probe("127.0.0.1", host.port()).await.unwrap();
    assert_eq!(seen.fingerprint, host.fingerprint());
    assert_eq!(seen.info.id, "host-1");
    assert_eq!(seen.info.name, "Living Room PC");
    let (_, info) = fetch_raw(host.port(), "/v1/info", None, None).await;
    assert!(info.get("pairingOpen").is_none());
    host.server.close().await;
}

#[tokio::test]
async fn refuses_pairing_when_no_pin_is_shown() {
    let host = start_host().await;
    let result = host.pair("1234", "client-1", "Bedroom PC").await;
    assert_eq!(refusal(result), refused(403, "not-pairing"));
    host.server.close().await;
}

fn wrong_pin(pin: &str) -> &'static str {
    if pin == "0000" {
        "0001"
    } else {
        "0000"
    }
}

#[tokio::test]
async fn refuses_a_wrong_pin_and_pairs_with_the_right_one() {
    let host = start_host().await;
    let pin = host.handlers.pairing.start().unwrap().pin;
    let result = host.pair(wrong_pin(&pin), "client-1", "Bedroom PC").await;
    assert_eq!(refusal(result), refused(403, "wrong-pin"));

    let paired = host.pair(&pin, "client-1", "Bedroom PC").await.unwrap();
    assert_eq!(paired.host_id, "host-1");
    assert_eq!(paired.host_name, "Living Room PC");
    assert_eq!(paired.fingerprint, host.fingerprint());
    assert!(paired.token.len() > 30);
    // Only the hash is kept on the host.
    let kept = host.handlers.clients.lock()["client-1"].hash.clone();
    assert_eq!(kept, hash_token(&paired.token));
    host.server.close().await;
}

#[tokio::test]
async fn serves_the_authenticated_routes_to_the_paired_client_only() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    let offer = vec![json!({ "id": "steam:1", "title": "Portal" })];
    assert_eq!(conn.library().await.unwrap(), offer);
    // The same offer with the host's clock (the games' last played are dated on it).
    let at = conn.library_at().await.unwrap();
    assert_eq!(at.games, offer);
    assert!(at.now.is_some_and(|now| now.is_number()));
    let media = |kind| conn.media("steam:1", kind);
    assert_eq!(
        media(MediaKindParam::Cover).await.unwrap(),
        Some(HostMedia {
            data: PNG.to_vec(),
            type_: "image/png".into()
        })
    );
    assert_eq!(media(MediaKindParam::Hero).await.unwrap(), None);
    let stream = conn.prepare_stream("steam:1").await.unwrap();
    assert_eq!(
        (stream.app.as_str(), stream.sunshine_port, stream.warning),
        ("PlayOut", 47989, None)
    );
    let err = conn.prepare_stream("steam:2").await.unwrap_err();
    assert_eq!(err.to_string(), "Not installed on this PC");
    assert_eq!(refusal::<()>(Err(err)), refused(409, "not-installed"));
    conn.stop_stream().await.unwrap();
    let last_pin = host.handlers.pairing.last_pin();
    assert_eq!(
        conn.moonlight_pair(last_pin.as_deref()).await.unwrap(),
        MoonlightPairAnswer {
            ok: true,
            error: None
        }
    );
    // Moonlight PINs are 4 digits: anything else is a bad request, never passed on to be refused later.
    for pin in ["123", "12345", "12345678", "12a4"] {
        assert_eq!(
            refusal(conn.moonlight_pair(Some(pin)).await),
            refused(400, "bad-request")
        );
    }

    let stranger = host.connect(&new_token());
    assert_eq!(
        refusal(stranger.library().await),
        refused(401, "unauthorized")
    );
    host.server.close().await;
}

#[tokio::test]
async fn reports_the_callers_launch_failure_once_on_v1_stream_status_and_needs_a_token() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    assert_eq!(conn.stream_status().await.unwrap(), StreamStatus::default());
    let failure = StreamLastError {
        game_id: "rom:nes/Zelda".into(),
        message: "Mesen (MESEN) is not installed or could not be found".into(),
    };
    host.handlers
        .launch_errors
        .lock()
        .insert("client-1".into(), failure.clone());
    assert_eq!(
        conn.stream_status().await.unwrap(),
        StreamStatus {
            last_error: Some(failure)
        }
    );
    // Read once: cleared.
    assert_eq!(conn.stream_status().await.unwrap(), StreamStatus::default());
    assert_eq!(
        fetch_raw(host.port(), "/v1/stream/status", None, None).await,
        unauthorized()
    );
    host.server.close().await;
}

// --- /v1/logins ------------------------------------------------------------------------------------------------

fn shared_logins() -> Value {
    json!({ "steamgriddb": { "apiKey": "fake-key-1" } })
}

#[tokio::test]
async fn logins_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.logins.lock() = Reply::Answer(shared_logins());
    assert_eq!(
        fetch_raw(host.port(), "/v1/logins", None, None).await,
        unauthorized()
    );
    let stranger = host.connect(&new_token());
    assert_eq!(refusal(stranger.logins().await).0, 401);
    host.server.close().await;
}

#[tokio::test]
async fn logins_answers_200_with_the_handlers_logins_for_the_calling_client() {
    let host = start_host().await;
    *host.handlers.logins.lock() = Reply::Answer(shared_logins());
    let token = host.paired().await;
    let conn = host.connect(&token);
    assert_eq!(conn.logins().await.unwrap(), Some(shared_logins()));
    assert_eq!(host.calls(), [("client-1".to_string(), Value::Null)]);
    let bearer = format!("Bearer {token}");
    assert_eq!(
        fetch_raw(host.port(), "/v1/logins", None, Some(&bearer)).await,
        (200, json!({ "logins": shared_logins() }))
    );
    host.server.close().await;
}

#[tokio::test]
async fn logins_answers_403_logins_off_when_the_handler_returns_none_the_client_reads_it_as_none() {
    let host = start_host().await;
    let token = host.paired().await;
    let bearer = format!("Bearer {token}");
    assert_eq!(
        fetch_raw(host.port(), "/v1/logins", None, Some(&bearer)).await,
        (403, json!({ "error": "logins-off" }))
    );
    assert_eq!(host.connect(&token).logins().await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn logins_reads_a_404_a_host_from_before_v1_logins_as_none() {
    let host = start_host().await;
    *host.handlers.logins.lock() = Reply::Refused(404, "not-found");
    let conn = host.paired_connection().await;
    assert_eq!(conn.logins().await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn logins_fails_on_a_500() {
    let host = start_host().await;
    *host.handlers.logins.lock() = Reply::Fails;
    let conn = host.paired_connection().await;
    assert_eq!(refusal(conn.logins().await).0, 500);
    host.server.close().await;
}

// --- /v1/library-tabs ------------------------------------------------------------------------------------------

fn my_tabs() -> Value {
    json!({ "v": 1, "tabs": [], "updatedAt": "2026-11-17T12:00:00.000Z", "by": "client-a" })
}

fn their_tabs() -> Value {
    json!({ "v": 1, "tabs": [], "updatedAt": "2026-11-17T12:05:00.000Z", "by": "host-1" })
}

fn tabs_reply(now: i64) -> Reply<LibraryTabsAnswer> {
    Reply::Answer(LibraryTabsAnswer {
        doc: their_tabs(),
        now,
    })
}

#[tokio::test]
async fn library_tabs_sends_this_pcs_copy_and_clock_and_reads_the_hosts() {
    let host = start_host().await;
    *host.handlers.tabs.lock() = tabs_reply(1234);
    let conn = host.paired_connection().await;
    let answer = conn.library_tabs(&my_tabs(), 99).await.unwrap().unwrap();
    assert_eq!(answer.doc, their_tabs());
    assert_eq!(answer.now, Some(json!(1234)));
    assert_eq!(
        host.calls(),
        [(
            "client-1".to_string(),
            json!({ "doc": my_tabs(), "now": 99 })
        )]
    );
    host.server.close().await;
}

#[tokio::test]
async fn library_tabs_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.tabs.lock() = tabs_reply(1);
    let (status, _) = fetch_raw(host.port(), "/v1/library-tabs", None, None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn library_tabs_answers_403_while_the_sync_is_off_the_client_reads_it_as_none() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    assert_eq!(conn.library_tabs(&my_tabs(), 1).await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn library_tabs_reads_a_404_an_older_host_as_none() {
    let host = start_host().await;
    *host.handlers.tabs.lock() = Reply::Refused(404, "not-found");
    let conn = host.paired_connection().await;
    assert_eq!(conn.library_tabs(&my_tabs(), 1).await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn library_tabs_refuses_a_body_over_its_cap_413() {
    let host = start_host().await;
    *host.handlers.tabs.lock() = tabs_reply(1);
    let conn = host.paired_connection().await;
    let mut huge = my_tabs();
    huge["pad"] = json!("x".repeat(300 * 1024));
    assert_eq!(refusal(conn.library_tabs(&huge, 1).await).0, 413);
    host.server.close().await;
}

// --- /v1/favorites ---------------------------------------------------------------------------------------------

fn my_favorites() -> Vec<Value> {
    vec![json!({ "id": "steam:1", "favorite": true, "at": 1_800_000_000_000_i64 })]
}

fn favorites_reply(entries: Vec<Value>, now: i64) -> Reply<FavoritesAnswer> {
    Reply::Answer(FavoritesAnswer { entries, now })
}

#[tokio::test]
async fn favorites_sends_this_pcs_proposals_and_clock_and_reads_the_hosts_favourites() {
    let host = start_host().await;
    let theirs = vec![json!({ "id": "steam:2", "favorite": true, "at": 0 })];
    *host.handlers.favorites.lock() = favorites_reply(theirs.clone(), 1234);
    let conn = host.paired_connection().await;
    let answer = conn.favorites(&my_favorites(), 99).await.unwrap().unwrap();
    assert_eq!(answer.entries, json!(theirs));
    assert_eq!(answer.now, Some(json!(1234)));
    assert_eq!(
        host.calls(),
        [(
            "client-1".to_string(),
            json!({ "entries": my_favorites(), "now": 99 })
        )]
    );
    host.server.close().await;
}

#[tokio::test]
async fn favorites_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.favorites.lock() = favorites_reply(vec![], 1);
    let (status, _) = fetch_raw(host.port(), "/v1/favorites", None, None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn favorites_answers_403_while_the_sync_is_off_the_client_reads_it_as_none() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    assert_eq!(conn.favorites(&my_favorites(), 1).await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn favorites_reads_a_404_an_older_host_without_the_endpoint_as_none() {
    let (server, old) = older_host().await;
    assert_eq!(old.favorites(&my_favorites(), 1).await.unwrap(), None);
    server.close().await;
}

#[tokio::test]
async fn favorites_refuses_a_body_over_its_cap_413() {
    let host = start_host().await;
    *host.handlers.favorites.lock() = favorites_reply(vec![], 1);
    let conn = host.paired_connection().await;
    let pad = "x".repeat(3 * 1024 * 1024);
    let huge = [json!({ "id": "x", "favorite": true, "at": 1, "pad": pad })];
    assert_eq!(refusal(conn.favorites(&huge, 1).await).0, 413);
    host.server.close().await;
}

// --- /v1/logins/igdb -------------------------------------------------------------------------------------------

fn my_igdb_login() -> Value {
    json!({
        "clientId": "client-id",
        "clientSecret": "client-secret",
        "changedAt": 5,
        "works": "works",
        "now": 99
    })
}

#[tokio::test]
async fn igdb_login_sends_this_pcs_igdb_login_and_reads_the_hosts() {
    let host = start_host().await;
    let mut theirs = my_igdb_login();
    theirs["clientSecret"] = json!("host-secret");
    theirs["now"] = json!(1234);
    *host.handlers.igdb_login.lock() = Reply::Answer(theirs.clone());
    let conn = host.paired_connection().await;
    let answer = conn.igdb_login(&my_igdb_login()).await.unwrap();
    assert_eq!(
        answer,
        IgdbLoginAnswer::Answer(theirs.as_object().unwrap().clone())
    );
    assert_eq!(host.calls(), [("client-1".to_string(), my_igdb_login())]);
    host.server.close().await;
}

#[tokio::test]
async fn igdb_login_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.igdb_login.lock() = Reply::Answer(json!({}));
    let (status, _) = fetch_raw(host.port(), "/v1/logins/igdb", Some("{}"), None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn igdb_login_answers_403_logins_off_while_sharing_is_off_the_client_reads_off() {
    let host = start_host().await;
    let token = host.paired().await;
    let bearer = format!("Bearer {token}");
    assert_eq!(
        fetch_raw(host.port(), "/v1/logins/igdb", Some("{}"), Some(&bearer)).await,
        (403, json!({ "error": "logins-off" }))
    );
    let answer = host.connect(&token).igdb_login(&my_igdb_login()).await;
    assert_eq!(answer.unwrap(), IgdbLoginAnswer::Off);
    host.server.close().await;
}

#[tokio::test]
async fn igdb_login_reads_a_404_an_older_host_without_the_endpoint_as_old() {
    let (server, old) = older_host().await;
    assert_eq!(
        old.igdb_login(&my_igdb_login()).await.unwrap(),
        IgdbLoginAnswer::Old
    );
    assert_eq!(old.review_scores(&[], 1).await.unwrap(), None);
    server.close().await;
}

#[tokio::test]
async fn igdb_login_refuses_a_body_over_its_cap_413() {
    let host = start_host().await;
    *host.handlers.igdb_login.lock() = Reply::Answer(json!({}));
    let conn = host.paired_connection().await;
    let mut huge = my_igdb_login();
    huge["pad"] = json!("x".repeat(8 * 1024));
    assert_eq!(refusal(conn.igdb_login(&huge).await).0, 413);
    host.server.close().await;
}

// --- /v1/review-scores -----------------------------------------------------------------------------------------

fn my_scores() -> Vec<Value> {
    vec![json!({ "id": "steam:1", "score": 80, "at": 1 })]
}

#[tokio::test]
async fn review_scores_sends_this_pcs_igdb_scores_and_clock_and_reads_how_many_the_host_took() {
    let host = start_host().await;
    *host.handlers.review_scores.lock() = Reply::Answer(ReviewScoresAnswer {
        taken: 1,
        now: 1234,
    });
    let conn = host.paired_connection().await;
    let answer = conn.review_scores(&my_scores(), 99).await.unwrap().unwrap();
    assert_eq!(answer.taken, json!(1));
    assert_eq!(answer.now, Some(json!(1234)));
    assert_eq!(
        host.calls(),
        [(
            "client-1".to_string(),
            json!({ "scores": my_scores(), "now": 99 })
        )]
    );
    host.server.close().await;
}

#[tokio::test]
async fn review_scores_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.review_scores.lock() = Reply::Answer(ReviewScoresAnswer { taken: 0, now: 1 });
    let (status, _) = fetch_raw(host.port(), "/v1/review-scores", Some("{}"), None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn review_scores_answers_403_when_refused_the_client_reads_it_as_none() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    assert_eq!(conn.review_scores(&my_scores(), 1).await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn review_scores_refuses_a_body_over_its_cap_413() {
    let host = start_host().await;
    *host.handlers.review_scores.lock() = Reply::Answer(ReviewScoresAnswer { taken: 0, now: 1 });
    let conn = host.paired_connection().await;
    let pad = "x".repeat(2 * 1024 * 1024);
    let huge = [json!({ "id": "x", "score": 1, "at": 1, "pad": pad })];
    assert_eq!(refusal(conn.review_scores(&huge, 1).await).0, 413);
    host.server.close().await;
}

// --- /v1/achievements ------------------------------------------------------------------------------------------

fn achievements_list() -> Value {
    json!({
        "provider": "steam",
        "total": 2,
        "unlocked": 1,
        "list": [
            { "id": "A", "name": "First", "unlocked": true },
            { "id": "B", "name": "Second", "unlocked": false }
        ]
    })
}

#[tokio::test]
async fn achievements_reads_the_hosts_list_of_a_game_by_its_offered_id() {
    let host = start_host().await;
    *host.handlers.achievements.lock() = Reply::Answer(achievements_list());
    let conn = host.paired_connection().await;
    assert_eq!(
        conn.achievements("manual:a/b c").await.unwrap(),
        Some(achievements_list())
    );
    assert_eq!(
        host.calls(),
        [("client-1".to_string(), json!("manual:a/b c"))]
    );
    host.server.close().await;
}

#[tokio::test]
async fn achievements_reads_none_as_none() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    assert_eq!(conn.achievements("steam:1").await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn achievements_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.achievements.lock() = Reply::Answer(achievements_list());
    let (status, _) = fetch_raw(host.port(), "/v1/achievements/steam%3A1", None, None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn achievements_reads_a_404_an_older_host_without_the_endpoint_as_none() {
    let (server, old) = older_host().await;
    assert_eq!(old.achievements("steam:1").await.unwrap(), None);
    server.close().await;
}

#[tokio::test]
async fn achievements_refuses_an_answer_over_its_cap() {
    let host = start_host().await;
    let mut huge = achievements_list();
    huge["pad"] = json!("x".repeat(5 * 1024 * 1024));
    *host.handlers.achievements.lock() = Reply::Answer(huge);
    let conn = host.paired_connection().await;
    assert!(conn.achievements("steam:1").await.is_err());
    host.server.close().await;
}

// --- /v1/playtime ----------------------------------------------------------------------------------------------

fn session() -> Value {
    json!({
        "id": "s_a",
        "game": "steam:1",
        "startedAt": "2026-11-17T10:00:00.000Z",
        "endedAt": "2026-11-17T11:00:00.000Z",
        "minutes": 60
    })
}

fn nothing_new() -> Reply<PlaytimeAnswer> {
    Reply::Answer(PlaytimeAnswer {
        now: 1,
        ..Default::default()
    })
}

#[tokio::test]
async fn playtime_sends_this_pcs_sessions_and_asks_for_the_hosts_and_reads_its_answer() {
    let host = start_host().await;
    *host.handlers.playtime.lock() = Reply::Answer(PlaytimeAnswer {
        took: 1,
        sessions: vec![session()],
        next: json!({ "at": 5, "id": "s_a" }),
        more: false,
        now: 1234,
        recent: None,
    });
    let conn = host.paired_connection().await;
    let request = PlaytimeRequest {
        sessions: Some(vec![session()]),
        games: Some(vec!["steam:1".into()]),
        after: Some(json!({ "at": 1, "id": "s_0" })),
        now: 99,
        ..Default::default()
    };
    let answer = conn.playtime(&request).await.unwrap().unwrap();
    assert_eq!(answer.took, Some(json!(1)));
    assert_eq!(answer.sessions, json!([session()]));
    assert_eq!(answer.next, json!({ "at": 5, "id": "s_a" }));
    assert_eq!(answer.more, Some(json!(false)));
    assert_eq!(answer.now, Some(json!(1234)));
    assert_eq!(answer.recent, None);
    assert_eq!(
        host.calls(),
        [(
            "client-1".to_string(),
            json!({
                "sessions": [session()],
                "games": ["steam:1"],
                "after": { "at": 1, "id": "s_0" },
                "now": 99
            })
        )]
    );
    host.server.close().await;
}

#[tokio::test]
async fn playtime_needs_the_bearer_token() {
    let host = start_host().await;
    *host.handlers.playtime.lock() = nothing_new();
    let (status, _) = fetch_raw(host.port(), "/v1/playtime", None, None).await;
    assert_eq!(status, 401);
    host.server.close().await;
}

#[tokio::test]
async fn playtime_answers_403_while_the_sync_is_off_the_client_reads_it_as_none() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    let request = PlaytimeRequest {
        sessions: Some(vec![session()]),
        now: 1,
        ..Default::default()
    };
    assert_eq!(conn.playtime(&request).await.unwrap(), None);
    host.server.close().await;
}

#[tokio::test]
async fn playtime_reads_a_404_an_older_host_without_the_endpoint_as_none() {
    let (server, old) = older_host().await;
    let request = PlaytimeRequest {
        games: Some(vec!["steam:1".into()]),
        after: Some(Value::Null),
        now: 1,
        ..Default::default()
    };
    assert_eq!(old.playtime(&request).await.unwrap(), None);
    server.close().await;
}

#[tokio::test]
async fn playtime_refuses_a_body_over_its_cap_413() {
    let host = start_host().await;
    *host.handlers.playtime.lock() = nothing_new();
    let conn = host.paired_connection().await;
    let mut huge = session();
    huge["pad"] = json!("x".repeat(3 * 1024 * 1024));
    let request = PlaytimeRequest {
        sessions: Some(vec![huge]),
        now: 1,
        ..Default::default()
    };
    assert_eq!(refusal(conn.playtime(&request).await).0, 413);
    host.server.close().await;
}

// --- downloads -------------------------------------------------------------------------------------------------

/// Options that count the bytes reported, and the count.
fn counted(from: Option<u64>) -> (DownloadOptions, Arc<AtomicI64>) {
    let reported = Arc::new(AtomicI64::new(0));
    let count = reported.clone();
    let options = DownloadOptions {
        from,
        on_bytes: Some(Arc::new(move |n| {
            count.fetch_add(n as i64, Ordering::SeqCst);
        })),
        ..Default::default()
    };
    (options, reported)
}

#[tokio::test]
async fn downloads_a_rom_file_whole_and_from_an_offset_range() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    let original = host.rom();
    assert_eq!(conn.rom_files(ROM).await.unwrap(), rom_list());
    // This PlayOut takes a PS3 game's PS3 HDD files, a game's texture packs and a Switch / Xbox 360 game's updates and
    // DLC (an older client asks for none of them).
    assert_eq!(
        host.handlers.rom_options.lock().last(),
        Some(&RomFilesOptions {
            ps3_hdd: true,
            textures: true,
            updates_dlc: true,
            ps3_installed: true
        })
    );

    let whole = host.file("whole.part");
    let (options, reported) = counted(None);
    conn.download_file(ROM, ROM_PATH, &whole, options)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&whole).unwrap(), original);
    assert_eq!(reported.load(Ordering::SeqCst), 4096);
    // Sent a moment ago, it still counts as being sent (the rest of a set may follow); later, no longer.
    let sent = || {
        host.server
            .files_being_sent()
            .contains(&host.handlers.rom_path)
    };
    assert!(sent());
    // The host has noted the end of the file by then (this side may have it a moment before).
    tokio::time::sleep(Duration::from_millis(100)).await;
    host.clock.fetch_add(RECENT_SEND_MS + 1, Ordering::SeqCst);
    assert!(!sent());
    host.clock.fetch_sub(RECENT_SEND_MS + 1, Ordering::SeqCst);

    // Resume: the .part already holds the first 1000 bytes.
    let resumed = host.file("resumed.part");
    std::fs::write(&resumed, &original[..1000]).unwrap();
    let (options, reported) = counted(Some(1000));
    conn.download_file(ROM, ROM_PATH, &resumed, options)
        .await
        .unwrap();
    assert_eq!(reported.load(Ordering::SeqCst), 3096);
    assert_eq!(std::fs::read(&resumed).unwrap(), original);

    // Already complete: nothing more to fetch.
    let (options, _) = counted(Some(4096));
    conn.download_file(ROM, ROM_PATH, &resumed, options)
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(&resumed).unwrap().len(), 4096);

    // Only files of the set are served.
    let outside = conn
        .download_file(
            ROM,
            "../secret.txt",
            &host.file("x.part"),
            DownloadOptions::default(),
        )
        .await;
    assert_eq!(refusal(outside).0, 404);
    host.server.close().await;
}

#[tokio::test]
async fn a_download_session_reuses_its_pinned_connections_for_many_files() {
    let host = start_host().await;
    let token = host.paired().await;
    let original = host.rom();
    let session = host.connect(&token).download_session().unwrap();
    for i in 0..6 {
        let dest = host.file(&format!("session-{i}.part"));
        session
            .download_file(ROM, ROM_PATH, &dest, DownloadOptions::default())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), original);
    }
    // One after another: the first connection served them all.
    assert_eq!(session.connections_opened(), 1);
    // Four at once, then a refused path (its error answer read whole), then one more over the kept connections.
    let parallel = join_all((0..4).map(|i| {
        let (session, dest) = (&session, host.file(&format!("parallel-{i}.part")));
        async move {
            session
                .download_file(ROM, ROM_PATH, &dest, DownloadOptions::default())
                .await
        }
    }));
    for result in parallel.await {
        result.unwrap();
    }
    let get = |path: &'static str, name: &str| {
        let (session, dest) = (session.clone(), host.file(name));
        async move {
            session
                .download_file(ROM, path, &dest, DownloadOptions::default())
                .await
        }
    };
    assert_eq!(refusal(get("../secret.txt", "y.part").await).0, 404);
    get(ROM_PATH, "z.part").await.unwrap();
    assert!((1..=4).contains(&session.connections_opened()));
    session.close();
    let closed = get(ROM_PATH, "w.part").await.unwrap_err();
    assert!(closed.to_string().contains("closed"));

    // Every connection of a session is pin-checked: another certificate is refused.
    let other = start_other_host().await;
    let wrong = connect_to(other.port(), host.fingerprint(), &token)
        .download_session()
        .unwrap();
    let result = wrong
        .download_file(
            ROM,
            ROM_PATH,
            &host.file("v.part"),
            DownloadOptions::default(),
        )
        .await;
    assert!(is_mismatch(result));
    assert_eq!(wrong.connections_opened(), 0);
    wrong.close();
    other.server.close().await;
    host.server.close().await;
}

#[tokio::test]
async fn refuses_a_host_that_presents_a_different_certificate_before_sending_the_token() {
    let host = start_host().await;
    let token = host.paired().await;
    let other = start_other_host().await;
    let conn = connect_to(other.port(), host.fingerprint(), &token);
    assert!(is_mismatch(conn.library().await));
    assert_eq!(other.auth_calls.load(Ordering::SeqCst), 0);
    other.server.close().await;
    host.server.close().await;
}

#[tokio::test]
async fn locks_out_the_address_after_five_wrong_pins() {
    let host = start_host().await;
    let pin = host.handlers.pairing.start().unwrap().pin;
    for _ in 0..5 {
        let result = host.pair(wrong_pin(&pin), "client-2", "Attic PC").await;
        assert_eq!(refusal(result).1, "wrong-pin");
    }
    let locked = host.pair(&pin, "client-2", "Attic PC").await;
    assert_eq!(refusal(locked), refused(403, "locked"));
    // Only that address: pairing stays open for others, so one stranger cannot block it.
    assert_eq!(host.handlers.pairing.locked_until(), None);
    assert!(!host.handlers.clients.lock().contains_key("client-2"));
    host.server.close().await;
}

#[tokio::test]
async fn unpairs_the_token_stops_working() {
    let host = start_host().await;
    let conn = host.paired_connection().await;
    conn.unpair().await.unwrap();
    assert_eq!(refusal(conn.library().await).0, 401);
    host.server.close().await;
}

#[tokio::test]
async fn answers_unknown_routes_and_bad_bodies_with_json_errors() {
    let host = start_host().await;
    let port = host.port();
    // Unknown routes need a token like the real ones, so they reveal nothing to strangers.
    assert_eq!(
        fetch_raw(port, "/v1/nope", None, None).await,
        unauthorized()
    );
    assert_eq!(
        fetch_raw(port, "/elsewhere", None, None).await,
        (404, json!({ "error": "not-found" }))
    );
    let big = "x".repeat(70 * 1024);
    let (status, _) = fetch_raw(port, "/v1/pair", Some(&big), None).await;
    assert_eq!(status, 413);
    assert_eq!(
        fetch_raw(port, "/v1/pair", Some("{nope"), None).await,
        (400, json!({ "error": "bad-json" }))
    );
    host.server.close().await;
}

/// Not in the original: JSON.parse takes half a surrogate pair and Buffer.toString bytes that are no UTF-8, serde_json
/// neither (the PORT-NOTE of parse_json).
#[test]
fn reads_an_answer_with_half_a_surrogate_pair_or_bytes_that_are_not_utf_8() {
    assert_eq!(
        parse_json(br#"{ "games": [{ "title": "Cut \ud83d" }, { "title": "\ud83d\ude00" }] }"#),
        Some(json!({ "games": [{ "title": "Cut \u{fffd}" }, { "title": "\u{1f600}" }] }))
    );
    assert_eq!(
        parse_json(b"{ \"message\": \"\xff\" }"),
        Some(json!({ "message": "\u{fffd}" }))
    );
    assert_eq!(parse_json(b"{nope"), None);
}

/// The host's side of the same: a TypeScript client's body is not refused for it.
#[tokio::test]
async fn takes_a_body_with_half_a_surrogate_pair() {
    let host = start_host().await;
    *host.handlers.igdb_login.lock() = Reply::Answer(json!({}));
    let token = host.paired().await;
    let bearer = format!("Bearer {token}");
    let body = r#"{"clientId":"\ud83d"}"#;
    let (status, _) = fetch_raw(host.port(), "/v1/logins/igdb", Some(body), Some(&bearer)).await;
    assert_eq!(status, 200);
    assert_eq!(
        host.calls(),
        [("client-1".to_string(), json!({ "clientId": "\u{fffd}" }))]
    );
    host.server.close().await;
}

// --- a peer that never finishes the handshake ------------------------------------------------------------------

/// Accepts TCP and says nothing: a wrong address typed in, or a device that is not PlayOut.
struct SilentPeer {
    port: u16,
    /// Connections it has open.
    held: Arc<AtomicUsize>,
    accepting: JoinHandle<()>,
}

impl SilentPeer {
    async fn start() -> SilentPeer {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let held = Arc::new(AtomicUsize::new(0));
        let count = held.clone();
        let accepting = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let count = count.clone();
                tokio::spawn(async move {
                    // Read and drop the ClientHello, so the client's close is noticed.
                    let mut buffer = [0; 1024];
                    while matches!(socket.read(&mut buffer).await, Ok(n) if n > 0) {}
                    count.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        SilentPeer {
            port,
            held,
            accepting,
        }
    }

    fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }

    async fn wait_closed(&self) {
        for _ in 0..50 {
            if self.held() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for SilentPeer {
    fn drop(&mut self) {
        self.accepting.abort();
    }
}

#[tokio::test]
async fn gives_up_on_a_probe_after_the_timeout_and_closes_the_connection() {
    let peer = SilentPeer::start().await;
    let quick = create_host_client(HostClientDeps {
        timeout_ms: Some(300),
    });
    let started = Instant::now();
    let err = quick.probe("127.0.0.1", peer.port).await.unwrap_err();
    assert!(err.to_string().contains("in time"));
    assert!(started.elapsed() < Duration::from_secs(3));
    peer.wait_closed().await;
    assert_eq!(peer.held(), 0);
}

#[tokio::test]
async fn cancels_a_download_right_away_while_the_handshake_is_still_pending() {
    let peer = SilentPeer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let conn = create_host_client(HostClientDeps {
        timeout_ms: Some(10_000),
    })
    .connect(ConnectOptions {
        address: "127.0.0.1".into(),
        port: peer.port,
        fingerprint: "ab".repeat(32),
        token: "t".into(),
    });
    let signal = CancellationToken::new();
    let options = DownloadOptions {
        signal: Some(signal.clone()),
        ..Default::default()
    };
    let dest = dir.path().join("never.bin");
    let pending = tokio::spawn(async move { conn.download_file("g", "f", &dest, options).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(peer.held(), 1);
    let started = Instant::now();
    signal.cancel();
    assert!(pending.await.unwrap().is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
    peer.wait_closed().await;
    assert_eq!(peer.held(), 0);
}

#[tokio::test]
async fn drops_connections_from_one_address_above_the_cap() {
    let host = start_host().await;
    let mut opened = Vec::new();
    for _ in 0..MAX_CONNECTIONS_PER_ADDRESS {
        opened.push(
            TcpStream::connect(("127.0.0.1", host.port()))
                .await
                .unwrap(),
        );
    }
    let mut extra = TcpStream::connect(("127.0.0.1", host.port()))
        .await
        .unwrap();
    let mut byte = [0; 1];
    let closed = tokio::time::timeout(Duration::from_secs(10), extra.read(&mut byte))
        .await
        .expect("the connection above the cap was not closed");
    assert!(!matches!(closed, Ok(n) if n > 0));
    // Once the others go, the address is welcome again.
    drop(extra);
    drop(opened);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let seen = client().probe("127.0.0.1", host.port()).await.unwrap();
    assert_eq!(seen.info.id, "host-1");
    host.server.close().await;
}
