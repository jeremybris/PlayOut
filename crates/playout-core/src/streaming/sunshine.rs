//! Sunshine (the GameStream host Moonlight connects to) run by PlayOut as a plain hidden child process: the portable
//! build, PlayOut's own config folder, no service, no tray icon and no admin. Its web API is only used from here
//! (localhost, Basic auth): Sunshine skips its CSRF check for requests without Origin or Referer, which are never
//! sent.

use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{anyhow, bail};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use futures::future::{BoxFuture, FutureExt, Shared};
use http_body_util::{BodyExt, Full};
use hyper::header::{CONNECTION, HOST};
use hyper_util::rt::TokioIo;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::translate_vars;
use playout_shared::types::{StreamingToolStatus, StreamingToolStatusState};
use rand::rngs::OsRng;
use rand::RngCore;
use regex::Regex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::Resumption;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, IpAddr, Ipv4Addr, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use super::pairing::is_moonlight_pin;
use super::tools::{
    ensure_github_tool, find_tool_file, read_installed_tool, GithubToolOptions, GithubToolSpec,
    InstalledTool, OnToolProgress, SUNSHINE_TOOL,
};
use super::upnp::PortProtocol;
use crate::achievements::gog::js::{js_slice_start, js_string};
use crate::emulator_setup::download::Fetch;
use crate::i18n::t_main;
use crate::launcher::launcher::SpawnError;
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;
use crate::util::fs::{path_exists, read_json, read_text_if_exists, SleepFn};
use crate::util::text::js_trim;

pub const SUNSHINE_EXE: &str = "sunshine.exe";
pub const SUNSHINE_USER: &str = "playout";
/// Sunshine's base (GameStream HTTP) port; the web API is on port + 1.
pub const SUNSHINE_DEFAULT_PORT: i64 = 47989;
/// The one app PlayOut offers: it runs PlayOut's stream launcher, which plays the game the client asked for.
pub const SUNSHINE_APP_NAME: &str = "PlayOut";

/// The ports Sunshine's own UPnP would forward for a base port (GameStream HTTPS, HTTP and RTSP over TCP; video,
/// control and audio over UDP). PlayOut forwards them itself and keeps Sunshine's UPnP off: Sunshine is ended by
/// force, which skips its own clean-up, so its mappings would stay on the router.
pub fn sunshine_ports(base: i64) -> Vec<(PortProtocol, i64)> {
    vec![
        (PortProtocol::Tcp, base - 5),
        (PortProtocol::Tcp, base),
        (PortProtocol::Tcp, base + 21),
        (PortProtocol::Udp, base + 9),
        (PortProtocol::Udp, base + 10),
        (PortProtocol::Udp, base + 11),
    ]
}

/// Windows' own tools by full path: a bare name is looked up in the current folder before PATH.
fn system_tool(parts: &[&str]) -> String {
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let root = env("SystemRoot")
        .or_else(|| env("windir"))
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let mut path = PathBuf::from(root).join("System32");
    path.extend(parts);
    path.to_string_lossy().into_owned()
}

const API_TIMEOUT_MS: u64 = 15_000;
/// POST /api/pin waits for Moonlight's handshake to finish before it answers.
const PIN_POST_TIMEOUT_MS: u64 = 60_000;
/// Sunshine tests every video encoder before it listens: about 30 s on its first start (seen on an Intel + NVIDIA
/// laptop).
const READY_TIMEOUT_MS: i64 = 120_000;
const STOP_TIMEOUT_MS: u64 = 5_000;
const CREDS_TIMEOUT_MS: u64 = 30_000;
/// After ending a leftover Sunshine: how many half-second checks for its ports to free up.
const ORPHAN_PORT_CHECKS: u32 = 10;
/// Restarts after a crash: back off, and give up after this many within the window.
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW_MS: i64 = 2 * 60_000;
/// The exit code reported for a Sunshine that could not be started at all (Node gave the system's error number).
const SPAWN_FAILED_CODE: i32 = -1;

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// Node's `stdio` option, the two values used here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpawnStdio {
    /// `['ignore', 'pipe', 'pipe']`: no input; what the program prints can be read.
    #[default]
    Pipe,
    /// `'ignore'`: all three streams go nowhere.
    Ignore,
}

/// Node's `SpawnOptions`, the parts a helper program is started with.
///
/// PORT-NOTE: `env` holds only the variables added to PlayOut's own environment (TS passed the merged
/// `{ ...process.env, ... }`; the child inherits PlayOut's environment either way).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnOptions {
    pub cwd: Option<PathBuf>,
    pub windows_hide: bool,
    pub stdio: SpawnStdio,
    pub env: IndexMap<String, String>,
}

/// What a started program prints.
pub type ProcessOutput = Box<dyn AsyncRead + Send + Unpin>;

/// A started program: the handle on its process, and its output when it is piped.
///
/// PORT-NOTE: Node told a process that ended (`'exit'`) from one whose output closed too (`'close'`). Here the first
/// is `process.exited()`, and the second is that plus the end of both streams.
pub struct SpawnedProcess {
    pub process: ChildProcess,
    pub stdout: Option<ProcessOutput>,
    pub stderr: Option<ProcessOutput>,
}

/// `spawn(command, args, options)`. It must not call back into the [`Sunshine`] it was given to.
///
/// PORT-NOTE: answers at once with the process or the error (Node reported both later, through the child's `'spawn'`
/// and `'error'` events), as the launcher's `LaunchIo::spawn` does.
pub type SpawnFn =
    Arc<dyn Fn(&str, &[String], SpawnOptions) -> Result<SpawnedProcess, SpawnError> + Send + Sync>;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The real spawn. Must be called inside a tokio runtime (a task follows the process until it exits).
fn default_spawn(
    command: &str,
    args: &[String],
    options: SpawnOptions,
) -> Result<SpawnedProcess, SpawnError> {
    let output = || match options.stdio {
        SpawnStdio::Pipe => Stdio::piped(),
        SpawnStdio::Ignore => Stdio::null(),
    };
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .envs(&options.env)
        .stdin(Stdio::null())
        .stdout(output())
        .stderr(output())
        .kill_on_drop(false);
    if let Some(cwd) = &options.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(windows)]
    if options.windows_hide {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|err| SpawnError::from_io(command, &err))?;
    crate::util::child_job::end_with_playout(&child);
    let stdout = child.stdout.take().map(|s| Box::new(s) as ProcessOutput);
    let stderr = child.stderr.take().map(|s| Box::new(s) as ProcessOutput);
    Ok(SpawnedProcess {
        process: ChildProcess::from_tokio(child),
        stdout,
        stderr,
    })
}

/// How a short command ended ([`run_for_exit`]).
struct CommandResult {
    code: i64,
    output: String,
}

async fn collect_output(stream: Option<ProcessOutput>, output: &Mutex<Vec<u8>>) {
    let Some(mut stream) = stream else {
        return;
    };
    let mut chunk = [0u8; 8192];
    while let Ok(n) = stream.read(&mut chunk).await {
        if n == 0 {
            break;
        }
        output.lock().extend_from_slice(&chunk[..n]);
    }
}

/// Run a short command hidden and resolve with its exit code (-1 when it could not start or timed out).
async fn run_for_exit(
    spawn: &SpawnFn,
    command: &str,
    args: &[String],
    options: SpawnOptions,
    timeout_ms: u64,
) -> CommandResult {
    let options = SpawnOptions {
        windows_hide: true,
        ..options
    };
    let Ok(started) = spawn(command, args, options) else {
        return CommandResult {
            code: -1,
            output: String::new(),
        };
    };
    let SpawnedProcess {
        process,
        stdout,
        stderr,
    } = started;
    let output = Mutex::new(Vec::new());
    let closed = timeout(Duration::from_millis(timeout_ms), async {
        tokio::join!(
            collect_output(stdout, &output),
            collect_output(stderr, &output)
        );
        process.exited().await.code
    })
    .await;
    let code = match closed {
        Ok(code) => code.map_or(-1, crate::launcher::types::node_exit_code),
        Err(_) => {
            process.kill();
            -1
        }
    };
    CommandResult {
        code,
        output: String::from_utf8_lossy(&output.into_inner()).into_owned(),
    }
}

/// End a process and everything it started.
fn taskkill_args(pid: u32) -> [String; 4] {
    [
        "/T".to_string(),
        "/F".to_string(),
        "/PID".to_string(),
        pid.to_string(),
    ]
}

/// sunshine.exe processes started from under `dir`, by their image path: only a copy of PlayOut's own release matches,
/// never an installed Sunshine or its service. Get-CimInstance needs no admin for the user's own processes; the folder
/// goes in through the environment so no quoting can break the command.
const OWN_PROCESSES_SCRIPT: &str = concat!(
    "$d = $env:PLAYOUT_SUNSHINE_DIR; Get-CimInstance Win32_Process -Filter \"Name='sunshine.exe'\" | ",
    "Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($d, [System.StringComparison]::OrdinalIgnoreCase) } | ",
    "ForEach-Object { $_.ProcessId }"
);

fn default_own_processes(spawn: SpawnFn) -> OwnProcessesFn {
    Arc::new(move |dir: &Path| {
        let spawn = spawn.clone();
        let mut dir = dir.to_string_lossy().into_owned();
        if !dir.ends_with(MAIN_SEPARATOR) {
            dir.push(MAIN_SEPARATOR);
        }
        async move {
            let result = run_for_exit(
                &spawn,
                &system_tool(&["WindowsPowerShell", "v1.0", "powershell.exe"]),
                &[
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    OWN_PROCESSES_SCRIPT.to_string(),
                ],
                SpawnOptions {
                    env: IndexMap::from([("PLAYOUT_SUNSHINE_DIR".to_string(), dir)]),
                    ..Default::default()
                },
                20_000,
            )
            .await;
            if result.code != 0 {
                return Ok(Vec::new());
            }
            Ok(result
                .output
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .filter(|pid| *pid > 0)
                .collect())
        }
        .boxed()
    })
}

// ---------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SunshineHttpRequest {
    pub method: String,
    pub url: String,
    pub headers: IndexMap<String, String>,
    pub body: Option<String>,
    pub timeout_ms: u64,
    /// Sunshine's certificate (`config/credentials/cacert.pem`), when it exists. The default request only talks to a
    /// server holding exactly this certificate, so the password never goes to whatever else listens on the port while
    /// Sunshine is down.
    pub pinned_cert_pem: Option<String>,
}

impl std::fmt::Debug for SunshineHttpRequest {
    // Without the headers: they hold the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SunshineHttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

/// The answer to a [`SunshineHttpRequest`] (TS: the inline `{ status, body }`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SunshineHttpResponse {
    pub status: u16,
    pub body: String,
}

pub type SunshineRequestFn = Arc<
    dyn Fn(SunshineHttpRequest) -> BoxFuture<'static, anyhow::Result<SunshineHttpResponse>>
        + Send
        + Sync,
>;

/// Where the Sunshine password lives between runs (the streaming service's encrypted secrets).
#[async_trait]
pub trait SecretSlot: Send + Sync {
    async fn get(&self) -> anyhow::Result<Option<String>>;
    async fn set(&self, value: &str) -> anyhow::Result<()>;
}

/// Whether something answers on 127.0.0.1:port.
pub type ProbePortFn = Arc<dyn Fn(i64) -> BoxFuture<'static, bool> + Send + Sync>;
/// PIDs of sunshine.exe processes running from under a folder.
pub type OwnProcessesFn =
    Arc<dyn Fn(&Path) -> BoxFuture<'static, anyhow::Result<Vec<u32>>> + Send + Sync>;
/// A clock (ms since the epoch).
pub type SunshineClock = Arc<dyn Fn() -> i64 + Send + Sync>;
/// Told of every status change.
pub type OnToolStatus = Arc<dyn Fn(StreamingToolStatus) + Send + Sync>;

#[derive(Clone)]
pub struct SunshineDeps {
    /// userData/streaming/sunshine: the release goes in `app/`, PlayOut's config for it in `config/`.
    pub root: PathBuf,
    pub log: Logger,
    pub spawn: Option<SpawnFn>,
    pub request: Option<SunshineRequestFn>,
    pub fetch: Option<Fetch>,
    /// Without one the password lives in memory and is set again on every start (harmless: --creds is quick).
    pub secret: Option<Arc<dyn SecretSlot>>,
    /// Whether something answers on 127.0.0.1:port.
    pub probe_port: Option<ProbePortFn>,
    /// PIDs of sunshine.exe processes running from under `dir` (copies an earlier PlayOut left behind).
    pub own_processes: Option<OwnProcessesFn>,
    pub sleep: Option<SleepFn>,
    pub now: Option<SunshineClock>,
    /// The release to use (tests).
    pub tool: Option<GithubToolSpec>,
    pub on_status: Option<OnToolStatus>,
    /// Sunshine closed on its own while it was meant to run (a crash, ended from Task Manager), not through `stop`: a
    /// stream it carried is over, whatever happens to the app it was running.
    ///
    /// PORT-NOTE: it cannot fail here, so the TS `catch` around it, which only logged, has nothing to catch.
    pub on_exit: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SunshineDeps {
    /// The defaults: the real processes, network and clock.
    pub fn new(root: impl Into<PathBuf>, log: Logger) -> Self {
        SunshineDeps {
            root: root.into(),
            log,
            spawn: None,
            request: None,
            fetch: None,
            secret: None,
            probe_port: None,
            own_processes: None,
            sleep: None,
            now: None,
            tool: None,
            on_status: None,
            on_exit: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SunshineConfig {
    /// The name Moonlight shows for this PC.
    pub name: String,
    pub port: Option<i64>,
    /// The command line Sunshine runs for the PlayOut app.
    pub app_command: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingPairing {
    pub id: String,
    pub name: String,
    pub address: String,
}

/// Sunshine's web API answered with an HTTP error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Sunshine {path}: HTTP {status}")]
pub struct SunshineApiError {
    pub status: u16,
    pub path: String,
    pub body: String,
}

/// [`Sunshine::approve_pairing`]'s options (TS: the inline object).
#[derive(Debug, Clone, Default)]
pub struct ApprovePairingOptions {
    pub client_address: String,
    pub pin: String,
    pub name: String,
    /// How long to wait for the request (default 90 s).
    pub timeout_ms: Option<i64>,
    pub signal: Option<CancellationToken>,
}

#[async_trait]
pub trait Sunshine: Send + Sync {
    fn status(&self) -> StreamingToolStatus;
    async fn ensure_installed(
        &self,
        on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool>;
    async fn configure(&self, config: &SunshineConfig) -> anyhow::Result<()>;
    /// Make sure Sunshine's stored login is PlayOut's (run before start; restarts a running Sunshine when it changed).
    async fn ensure_credentials(&self) -> anyhow::Result<()>;
    /// Start it hidden (restarted if it dies) and wait until its API answers.
    async fn start(&self) -> anyhow::Result<()>;
    async fn stop(&self);
    fn running(&self) -> bool;
    /// Another Sunshine (an installed one, or a service) already holds the ports.
    async fn port_in_use(&self) -> bool;
    /// Call Sunshine's web API (default method: GET) and get its JSON answer; `{}` for an empty one.
    async fn api(
        &self,
        path: &str,
        method: Option<&str>,
        body: Option<Value>,
    ) -> anyhow::Result<Value>;
    async fn pending_pairings(&self) -> anyhow::Result<Vec<PendingPairing>>;
    /// Wait for Moonlight's pairing request from `client_address` and approve it with the PIN. True when Sunshine says
    /// the pairing finished; false when no request came in time or the handshake failed.
    async fn approve_pairing(&self, options: ApprovePairingOptions) -> anyhow::Result<bool>;
    /// End the running app (and with it the stream).
    async fn close_app(&self) -> anyhow::Result<()>;
    async fn unpair_all(&self) -> anyhow::Result<()>;
    /// Virtual controllers need the ViGEmBus driver; without it the host gets keyboard and mouse only.
    async fn controller_driver_installed(&self) -> bool;
    fn dispose(&self);
}

// ---------------------------------------------------------------------------
// Config files and helpers
// ---------------------------------------------------------------------------

/// `sunshine.conf`: absolute paths for everything, so the release folder can be replaced without losing state.
pub fn sunshine_conf(config_dir: impl AsRef<Path>, config: &SunshineConfig) -> String {
    let config_dir = config_dir.as_ref();
    let clean = config.name.replace(['\r', '\n', '#', '='], " ");
    let name = match js_slice_start(js_trim(&clean), 64) {
        "" => "PlayOut",
        name => name,
    };
    let file = |parts: &[&str]| -> String {
        let mut path = config_dir.to_path_buf();
        path.extend(parts);
        path.to_string_lossy().into_owned()
    };
    let port = config.port.unwrap_or(SUNSHINE_DEFAULT_PORT).to_string();
    let lines: [(&str, String); 12] = [
        ("sunshine_name", name.to_string()),
        ("port", port),
        ("file_apps", file(&["apps.json"])),
        // Sunshine keeps the login and the paired clients in the same state file by default.
        ("credentials_file", file(&["sunshine_state.json"])),
        ("file_state", file(&["sunshine_state.json"])),
        ("log_path", file(&["sunshine.log"])),
        ("pkey", file(&["credentials", "cakey.pem"])),
        ("cert", file(&["credentials", "cacert.pem"])),
        // The web API stays reachable from this PC only: PlayOut is its one user.
        ("origin_web_ui_allowed", "pc".to_string()),
        // PlayOut forwards Sunshine's ports itself (sunshine_ports): Sunshine's own mappings outlive a forced stop.
        ("upnp", "disabled".to_string()),
        ("system_tray", "disabled".to_string()),
        ("min_log_level", "info".to_string()),
    ];
    lines
        .iter()
        .map(|(key, value)| format!("{key} = {value}\r\n"))
        .collect()
}

/// `apps.json`: the single PlayOut app. Not auto-detached and waiting for the whole process group, so the stream lasts
/// exactly as long as the launcher (and the game it waits for) runs.
pub fn sunshine_apps(app_command: &str) -> String {
    let apps = json!({
        "env": {},
        "apps": [
            {
                "name": SUNSHINE_APP_NAME,
                "cmd": app_command,
                "auto-detach": false,
                "wait-all": true,
                "exit-timeout": 5
            }
        ]
    });
    format!("{apps:#}")
}

static BRACKETED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([^\]]+)\](?::[0-9]+)?$").expect("static regex"));
static V4_PORT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([0-9]+\.[0-9]+\.[0-9]+\.[0-9]+):[0-9]+$").expect("static regex")
});

/// Sunshine's address strings (IPv4-mapped IPv6, brackets, a port) and ours, reduced to the bare address.
pub fn normalize_address(address: &str) -> String {
    let mut a = js_trim(address).to_lowercase();
    if let Some(m) = BRACKETED.captures(&a) {
        a = m[1].to_string();
    }
    if let Some(m) = V4_PORT.captures(&a) {
        a = m[1].to_string();
    }
    match a.strip_prefix("::ffff:") {
        Some(v4) if v4.contains('.') => v4.to_string(),
        _ => a,
    }
}

/// Whether Sunshine's state file holds this login (its hash = hex(sha256(password + salt))).
pub fn credentials_match(state: &Value, user: &str, password: &str) -> bool {
    let text = |field: &str| state.get(field).and_then(Value::as_str);
    let (Some(name), Some(salt), Some(stored)) = (text("username"), text("salt"), text("password"))
    else {
        return false;
    };
    let hash = hex::encode(Sha256::digest(format!("{password}{salt}")));
    name == user && hash == stored.to_lowercase()
}

// ---------------------------------------------------------------------------
// The pinned request
// ---------------------------------------------------------------------------

/// Takes any certificate: [`pinned_socket`] compares it with the pin right after the handshake, before anything is
/// sent. The handshake's signature is still checked, so the server does hold that certificate's key.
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

/// No SNI (Sunshine is reached by address) and no session reuse, so every connection shows its certificate.
static TLS: LazyLock<Result<Arc<ClientConfig>, rustls::Error>> = LazyLock::new(|| {
    // rustls marks it deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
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

/// `work`, unless Sunshine takes longer than `ms` over it.
async fn answer_within<T>(
    ms: u64,
    work: impl std::future::Future<Output = T>,
) -> anyhow::Result<T> {
    timeout(Duration::from_millis(ms), work)
        .await
        .map_err(|_| anyhow!("Sunshine did not answer in time"))
}

/// A TLS connection to `url`, kept only when the server shows exactly `cert_pem`.
async fn pinned_socket(
    url: &url::Url,
    cert_pem: &str,
    timeout_ms: u64,
) -> anyhow::Result<TlsStream<TcpStream>> {
    let expected = CertificateDer::from_pem_slice(cert_pem.as_bytes())
        .map_err(|err| anyhow!("Sunshine's certificate is not readable: {err}"))?;
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("no host in {url}"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| anyhow!("no port in {url}"))?;
    let config = TLS.as_ref().map_err(|err| anyhow!(err.clone()))?.clone();
    // Sunshine's certificate is self-signed, so the CA check is off and the pin below is the whole check. The name is
    // never sent and never checked.
    let name = ServerName::IpAddress(IpAddr::V4(Ipv4Addr::from([127, 0, 0, 1])));
    let socket = answer_within(timeout_ms, async {
        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        TlsConnector::from(config).connect(name, tcp).await
    })
    .await??;
    let shown = socket
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first);
    if shown != Some(&expected) {
        bail!("the program on {host}:{port} is not PlayOut's Sunshine (certificate mismatch)");
    }
    Ok(socket)
}

/// HTTPS to localhost, sent only after the server proved it holds Sunshine's own certificate: the request (and its
/// Basic-auth password) is written on a connection that already passed the pin.
pub async fn pinned_sunshine_request(
    req: SunshineHttpRequest,
) -> anyhow::Result<SunshineHttpResponse> {
    let Some(cert_pem) = req.pinned_cert_pem.as_deref().filter(|c| !c.is_empty()) else {
        bail!("Sunshine's certificate is not there yet");
    };
    let url = url::Url::parse(&req.url)?;
    let socket = pinned_socket(&url, cert_pem, req.timeout_ms).await?;

    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    let authority = match (url.host_str().unwrap_or_default(), url.port()) {
        (host, Some(port)) => format!("{host}:{port}"),
        (host, None) => host.to_string(),
    };
    let mut builder = hyper::Request::builder()
        .method(req.method.as_str())
        .uri(target)
        .header(HOST, authority)
        .header(CONNECTION, "close");
    for (name, value) in &req.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder.body(Full::new(Bytes::from(req.body.unwrap_or_default())))?;

    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(socket)).await?;
    // The connection is for this one request: it ends with it, also when the caller gives up.
    let _connection = AbortOnDrop(
        tokio::spawn(async move {
            let _ = connection.await;
        })
        .abort_handle(),
    );
    // As a Node socket's timeout, the limit is on silence, not on the whole answer.
    let response = answer_within(req.timeout_ms, sender.send_request(request)).await??;
    let status = response.status().as_u16();
    let mut incoming = response.into_body();
    let mut body: Vec<u8> = Vec::new();
    while let Some(frame) = answer_within(req.timeout_ms, incoming.frame()).await? {
        if let Ok(data) = frame?.into_data() {
            body.extend_from_slice(&data);
        }
    }
    Ok(SunshineHttpResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// Ends a task when dropped.
struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn default_probe_port(port: i64) -> BoxFuture<'static, bool> {
    async move {
        let Ok(port) = u16::try_from(port) else {
            return false;
        };
        let connected = timeout(
            Duration::from_millis(1000),
            TcpStream::connect(("127.0.0.1", port)),
        )
        .await;
        matches!(connected, Ok(Ok(_)))
    }
    .boxed()
}

// ---------------------------------------------------------------------------
// The host process
// ---------------------------------------------------------------------------

fn tool_status(state: StreamingToolStatusState, version: Option<String>) -> StreamingToolStatus {
    StreamingToolStatus {
        state,
        version,
        percent: None,
        error: None,
    }
}

fn error_status(version: Option<String>, error: String) -> StreamingToolStatus {
    StreamingToolStatus {
        error: Some(error),
        ..tool_status(StreamingToolStatusState::Error, version)
    }
}

/// A sunshine.exe PlayOut started.
struct SunshineProcess {
    child: ChildProcess,
    /// Cancelled once the process ended, that was acted on, and its output closed (Node's `'close'`).
    closed: CancellationToken,
}

impl SunshineProcess {
    fn alive(&self) -> bool {
        !self.child.has_exited() && !self.child.killed()
    }
}

/// The start in progress. An anyhow error cannot be cloned, so its waiters share it ([`own_error`]).
type Starting = Shared<BoxFuture<'static, Result<(), Arc<anyhow::Error>>>>;

/// A shared error as one waiter's own, a [`SunshineApiError`] still recognisable.
fn own_error(err: Arc<anyhow::Error>) -> anyhow::Error {
    match err.downcast_ref::<SunshineApiError>() {
        Some(api) => api.clone().into(),
        None => anyhow!("{err}"),
    }
}

struct State {
    current: StreamingToolStatus,
    exe: Option<PathBuf>,
    port: i64,
    child: Option<Arc<SunshineProcess>>,
    wanted: bool,
    restarts: Vec<i64>,
    restart_timer: Option<AbortHandle>,
    disposed: bool,
    /// The start in progress: overlapping callers share it instead of launching a second, untracked sunshine.exe.
    starting: Option<Starting>,
    /// The runtime Sunshine was started in: `dispose` may be called from outside it.
    runtime: Option<Handle>,
}

impl State {
    fn alive(&self) -> bool {
        self.child.as_ref().is_some_and(|child| child.alive())
    }

    /// `child === proc`.
    fn is_child(&self, proc: &Arc<SunshineProcess>) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| Arc::ptr_eq(child, proc))
    }
}

struct Inner {
    spawn: SpawnFn,
    request: SunshineRequestFn,
    fetch: Option<Fetch>,
    secret: Option<Arc<dyn SecretSlot>>,
    probe_port: ProbePortFn,
    own_processes: OwnProcessesFn,
    sleep: SleepFn,
    now: SunshineClock,
    tool: Option<GithubToolSpec>,
    on_status: Option<OnToolStatus>,
    on_exit: Option<Arc<dyn Fn() + Send + Sync>>,
    log: Logger,
    tool_root: PathBuf,
    config_dir: PathBuf,
    conf_path: PathBuf,
    state_path: PathBuf,
    cert_path: PathBuf,
    state: Mutex<State>,
    /// Held while the password is read or made, so that two first callers do not make two.
    password: tokio::sync::Mutex<Option<String>>,
}

/// The [`Sunshine`] that runs the real program ([`create_sunshine`]).
struct SunshineHost {
    inner: Arc<Inner>,
}

pub fn create_sunshine(deps: SunshineDeps) -> Arc<dyn Sunshine> {
    let spawn = deps.spawn.unwrap_or_else(|| Arc::new(default_spawn));
    let config_dir = deps.root.join("config");
    Arc::new(SunshineHost {
        inner: Arc::new(Inner {
            request: deps
                .request
                .unwrap_or_else(|| Arc::new(|req| pinned_sunshine_request(req).boxed())),
            fetch: deps.fetch,
            secret: deps.secret,
            probe_port: deps
                .probe_port
                .unwrap_or_else(|| Arc::new(default_probe_port)),
            own_processes: deps
                .own_processes
                .unwrap_or_else(|| default_own_processes(spawn.clone())),
            sleep: deps
                .sleep
                .unwrap_or_else(|| Arc::new(|ms| sleep(Duration::from_millis(ms)).boxed())),
            now: deps
                .now
                .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
            tool: deps.tool,
            on_status: deps.on_status,
            on_exit: deps.on_exit,
            log: deps.log,
            spawn,
            tool_root: deps.root.join("app"),
            conf_path: config_dir.join("sunshine.conf"),
            state_path: config_dir.join("sunshine_state.json"),
            cert_path: config_dir.join("credentials").join("cacert.pem"),
            config_dir,
            state: Mutex::new(State {
                current: tool_status(StreamingToolStatusState::Missing, None),
                exe: None,
                port: SUNSHINE_DEFAULT_PORT,
                child: None,
                wanted: false,
                restarts: Vec::new(),
                restart_timer: None,
                disposed: false,
                starting: None,
                runtime: None,
            }),
            password: tokio::sync::Mutex::new(None),
        }),
    })
}

static ERROR_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)(?:Fatal|Error):").expect("static regex"));
static WARNING_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)Warning:").expect("static regex"));

/// One line Sunshine printed. It logs every frame-rate tick at info; only what may matter is kept (its own log has
/// the rest).
fn log_line(log: &Logger, line: &str) {
    let text = js_trim(line);
    if ERROR_LINE.is_match(text) {
        log.warn(format!("Sunshine: {}", js_slice_start(text, 500)));
    } else if WARNING_LINE.is_match(text) {
        log.info(format!("Sunshine: {}", js_slice_start(text, 500)));
    }
}

/// Log a stream's lines until it closes.
async fn watch_output(stream: Option<ProcessOutput>, log: Logger) {
    let Some(stream) = stream else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line: Vec<u8> = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(n) if n > 0 => {
                for part in String::from_utf8_lossy(&line).split(['\r', '\n']) {
                    log_line(&log, part);
                }
            }
            _ => return,
        }
    }
}

impl Inner {
    /// Must not be called with the state locked: the listener may ask for the status.
    fn set_status(&self, next: StreamingToolStatus) {
        self.state.lock().current = next.clone();
        if let Some(on_status) = &self.on_status {
            on_status(next);
        }
    }

    /// The version of the current status.
    fn version(&self) -> Option<String> {
        self.state.lock().current.version.clone()
    }

    async fn find_exe(&self) -> Option<PathBuf> {
        if let Some(exe) = self.state.lock().exe.clone() {
            return Some(exe);
        }
        let installed = read_installed_tool(&self.tool_root).await?;
        let exe = find_tool_file(&installed.dir, SUNSHINE_EXE, None).await;
        let missing = {
            let mut state = self.state.lock();
            state.exe = exe.clone();
            state.current.state == StreamingToolStatusState::Missing
        };
        if exe.is_some() && missing {
            self.set_status(tool_status(
                StreamingToolStatusState::Installed,
                Some(installed.tag),
            ));
        }
        exe
    }

    async fn require_exe(&self) -> anyhow::Result<PathBuf> {
        match self.find_exe().await {
            Some(exe) => Ok(exe),
            None => bail!(t_main("mainStreaming.sunshine.notInstalled", None)),
        }
    }

    async fn load_password(&self) -> anyhow::Result<String> {
        let mut password = self.password.lock().await;
        if let Some(known) = password.as_ref() {
            return Ok(known.clone());
        }
        let saved = match &self.secret {
            Some(secret) => secret.get().await.ok().flatten(),
            None => None,
        };
        if let Some(saved) = saved.filter(|p| !p.is_empty()) {
            *password = Some(saved.clone());
            return Ok(saved);
        }
        // Hex only: it goes on Sunshine's command line, where quoting rules differ between programs.
        let mut bytes = [0u8; 24];
        OsRng.fill_bytes(&mut bytes);
        let made = hex::encode(bytes);
        *password = Some(made.clone());
        if let Some(secret) = &self.secret {
            secret.set(&made).await?;
        }
        Ok(made)
    }

    /// Start sunshine.exe, unless one is running. The state is locked meanwhile: a second copy would lose track of
    /// the first (which then outlives PlayOut) and fail on the busy ports anyway.
    fn launch(self: &Arc<Self>, state: &mut State, path: &Path) -> Arc<SunshineProcess> {
        if let Some(child) = state.child.as_ref().filter(|child| child.alive()) {
            return child.clone();
        }
        state.runtime = Handle::try_current().ok();
        let started = (self.spawn)(
            &path.to_string_lossy(),
            &[self.conf_path.to_string_lossy().into_owned()],
            SpawnOptions {
                cwd: path.parent().map(Path::to_path_buf),
                windows_hide: true,
                ..Default::default()
            },
        );
        let SpawnedProcess {
            process,
            stdout,
            stderr,
        } = started.unwrap_or_else(|err| {
            // PORT-NOTE: it counts as closed at once. Node said so a moment later, after a first call to the API whose
            // failure (no certificate, nothing listening) then stood in the message as the reason.
            self.log.warn(format!("Sunshine could not run: {err}"));
            let process = ChildProcess::new(None);
            process.emit_exit(Some(SPAWN_FAILED_CODE), None);
            SpawnedProcess {
                process,
                stdout: None,
                stderr: None,
            }
        });
        let proc = Arc::new(SunshineProcess {
            child: process,
            closed: CancellationToken::new(),
        });
        state.child = Some(proc.clone());

        let output = tokio::spawn(futures::future::join(
            watch_output(stdout, self.log.clone()),
            watch_output(stderr, self.log.clone()),
        ));
        let (inner, watched, path) = (self.clone(), proc.clone(), path.to_path_buf());
        tokio::spawn(async move {
            // Acted on when the process ends, not when its output closes: that waits for every holder of the output
            // pipes, and the app Sunshine started may be one of them and outlive it.
            let exit = watched.child.exited().await;
            inner.on_gone(&watched, &path, exit.code);
            let _ = output.await;
            watched.closed.cancel();
        });
        proc
    }

    /// The process ended: start it again when it was meant to run.
    fn on_gone(self: &Arc<Self>, proc: &Arc<SunshineProcess>, path: &Path, code: Option<i32>) {
        let (expected, current) = {
            let mut state = self.state.lock();
            if state.is_child(proc) {
                state.child = None;
            }
            (!state.wanted || state.disposed, state.current.clone())
        };
        if expected {
            if current.state == StreamingToolStatusState::Running {
                self.set_status(tool_status(
                    StreamingToolStatusState::Installed,
                    current.version,
                ));
            }
            return;
        }
        let code = match code {
            None => "null".to_string(),
            Some(SPAWN_FAILED_CODE) => SPAWN_FAILED_CODE.to_string(),
            Some(code) => crate::launcher::types::node_exit_code(code).to_string(),
        };
        self.log
            .warn(format!("Sunshine exited (code {code}); restarting"));
        if let Some(on_exit) = &self.on_exit {
            on_exit();
        }
        let t = (self.now)();
        let version = {
            let mut state = self.state.lock();
            state.restarts.retain(|at| t - at < RESTART_WINDOW_MS);
            state.restarts.push(t);
            if state.restarts.len() <= MAX_RESTARTS {
                let delay = (1000u64 << (state.restarts.len() - 1)).min(30_000);
                let (inner, path) = (self.clone(), path.to_path_buf());
                // It cannot run before its handle is stored: it needs the lock held here.
                let timer = tokio::spawn(async move {
                    sleep(Duration::from_millis(delay)).await;
                    let mut state = inner.state.lock();
                    state.restart_timer = None;
                    if state.wanted && !state.disposed && state.child.is_none() {
                        inner.launch(&mut state, &path);
                    }
                });
                state.restart_timer = Some(timer.abort_handle());
                return;
            }
            state.wanted = false;
            state.current.version.clone()
        };
        self.set_status(error_status(
            version,
            t_main("mainStreaming.sunshine.keepsClosing", None),
        ));
    }

    async fn api(&self, path: &str, method: &str, body: Option<Value>) -> anyhow::Result<Value> {
        let pass = self.load_password().await?;
        let login = STANDARD.encode(format!("{SUNSHINE_USER}:{pass}"));
        let mut headers = IndexMap::from([
            ("Authorization".to_string(), format!("Basic {login}")),
            ("Accept".to_string(), "application/json".to_string()),
        ]);
        let mut payload = None;
        if body.is_some() || method != "GET" {
            // Sunshine refuses POSTs that are not JSON, even empty ones.
            let body = body.filter(|b| !b.is_null()).unwrap_or_else(|| json!({}));
            payload = Some(body.to_string());
            headers.insert("Content-Type".to_string(), "application/json".to_string());
        }
        // Read on every call: Sunshine makes the certificate on its first start, and again if the file goes missing.
        let pinned_cert_pem = read_text_if_exists(&self.cert_path).await;
        let port = self.state.lock().port;
        let res = (self.request)(SunshineHttpRequest {
            method: method.to_string(),
            url: format!("https://127.0.0.1:{}{path}", port + 1),
            headers,
            body: payload,
            timeout_ms: if path == "/api/pin" && method == "POST" {
                PIN_POST_TIMEOUT_MS
            } else {
                API_TIMEOUT_MS
            },
            pinned_cert_pem,
        })
        .await?;
        if !(200..300).contains(&res.status) {
            return Err(SunshineApiError {
                status: res.status,
                path: path.to_string(),
                body: res.body,
            }
            .into());
        }
        if js_trim(&res.body).is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str(&res.body).map_err(|_| anyhow!("Sunshine {path}: unreadable answer"))
    }

    async fn wait_ready(&self, proc: &Arc<SunshineProcess>) -> anyhow::Result<()> {
        let deadline = (self.now)() + READY_TIMEOUT_MS;
        let mut last = String::new();
        // The text with the last failure when there was one, else the plain one.
        let message = |with_reason: &str, plain: &str, last: &str| {
            if last.is_empty() {
                anyhow!(t_main(plain, None))
            } else {
                anyhow!(t_main(
                    with_reason,
                    Some(&translate_vars! { "error" => last })
                ))
            }
        };
        while (self.now)() < deadline {
            if proc.child.has_exited() || !self.state.lock().is_child(proc) {
                return Err(message(
                    "mainStreaming.sunshine.closedWhileStartingWhy",
                    "mainStreaming.sunshine.closedWhileStarting",
                    &last,
                ));
            }
            match self.api("/api/apps", "GET", None).await {
                Ok(_) => return Ok(()),
                Err(err) => {
                    last = err.to_string();
                    // A wrong login is not going to fix itself by waiting.
                    if err
                        .downcast_ref::<SunshineApiError>()
                        .is_some_and(|api| api.status == 401)
                    {
                        return Err(err);
                    }
                }
            }
            (self.sleep)(500).await;
        }
        Err(message(
            "mainStreaming.sunshine.notStartedWhy",
            "mainStreaming.sunshine.notStarted",
            &last,
        ))
    }

    /// The part of a stop that happens at once: no restart any more, and the process told to end. The process to wait
    /// for ([`Inner::finish_stop`]), if there is one.
    fn begin_stop(&self) -> Option<Arc<SunshineProcess>> {
        let proc = {
            let mut state = self.state.lock();
            state.wanted = false;
            if let Some(timer) = state.restart_timer.take() {
                timer.abort();
            }
            match state.child.clone().filter(|p| !p.child.has_exited()) {
                Some(proc) => proc,
                None => {
                    state.child = None;
                    return None;
                }
            }
        };
        // The whole tree: the app Sunshine runs (PlayOut's stream launcher) goes too.
        let asked = proc.child.pid().is_some_and(|pid| {
            (self.spawn)(
                &system_tool(&["taskkill.exe"]),
                &taskkill_args(pid),
                SpawnOptions {
                    windows_hide: true,
                    stdio: SpawnStdio::Ignore,
                    ..Default::default()
                },
            )
            .is_ok()
        });
        if !asked {
            proc.child.kill();
        }
        Some(proc)
    }

    async fn finish_stop(&self, proc: Arc<SunshineProcess>) {
        let closed = timeout(
            Duration::from_millis(STOP_TIMEOUT_MS),
            proc.closed.cancelled(),
        );
        if closed.await.is_err() {
            // taskkill could not end it (or never ran): the direct kill is the last resort.
            proc.child.kill();
        }
        let mut state = self.state.lock();
        if state.is_child(&proc) {
            state.child = None;
        }
    }

    async fn stop(&self) {
        if let Some(proc) = self.begin_stop() {
            self.finish_stop(proc).await;
        }
    }

    async fn port_in_use(&self) -> bool {
        let port = self.state.lock().port;
        let (base, web) = tokio::join!((self.probe_port)(port), (self.probe_port)(port + 1));
        base || web
    }

    /// End sunshine.exe copies left running from PlayOut's own release folder. Windows does not end child processes
    /// with their parent, so a crash (or PlayOut ended from Task Manager) leaves Sunshine holding its ports, and every
    /// later start would take it for someone else's Sunshine. True when the ports are free afterwards.
    async fn clear_orphans(&self) -> bool {
        let mut pids = (self.own_processes)(&self.tool_root)
            .await
            .unwrap_or_default();
        let own = self
            .state
            .lock()
            .child
            .as_ref()
            .and_then(|child| child.child.pid());
        pids.retain(|pid| Some(*pid) != own);
        if pids.is_empty() {
            return false;
        }
        self.log.warn(format!(
            "Sunshine: ending {} copy(ies) left running by an earlier PlayOut",
            pids.len()
        ));
        for pid in pids {
            run_for_exit(
                &self.spawn,
                &system_tool(&["taskkill.exe"]),
                &taskkill_args(pid),
                SpawnOptions::default(),
                10_000,
            )
            .await;
        }
        // The ports are released a moment after the process is gone.
        for _ in 0..ORPHAN_PORT_CHECKS {
            if !self.port_in_use().await {
                return true;
            }
            (self.sleep)(500).await;
        }
        false
    }

    async fn start_now(self: &Arc<Self>) -> anyhow::Result<()> {
        let path = self.require_exe().await?;
        if self.port_in_use().await && !self.clear_orphans().await {
            let port = {
                let mut state = self.state.lock();
                state.wanted = false;
                state.port
            };
            bail!(t_main(
                "mainStreaming.sunshine.otherCopy",
                Some(&translate_vars! { "port" => port, "port2" => port + 1 }),
            ));
        }
        let proc = {
            let mut state = self.state.lock();
            state.restarts.clear();
            self.launch(&mut state, &path)
        };
        if let Err(err) = self.wait_ready(&proc).await {
            self.stop().await;
            self.set_status(error_status(self.version(), err.to_string()));
            return Err(err);
        }
        self.set_status(tool_status(
            StreamingToolStatusState::Running,
            self.version(),
        ));
        self.log.info("Sunshine: running");
        Ok(())
    }

    async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        let starting = {
            let mut state = self.state.lock();
            if state.disposed {
                bail!("Sunshine was shut down");
            }
            if let Some(starting) = &state.starting {
                starting.clone()
            } else {
                state.wanted = true;
                if state.alive() {
                    return Ok(());
                }
                let inner = self.clone();
                // Spawned: like a promise, it goes on when its first caller gives up. It cannot clear `starting`
                // before it is set: it needs the lock held here.
                let task = crate::main_process::spawn_awaited(async move {
                    let result = crate::main_process::caught(inner.start_now()).await;
                    inner.state.lock().starting = None;
                    result
                });
                let starting: Starting = async move {
                    match task.await {
                        Ok(result) => result.map_err(Arc::new),
                        Err(err) => Err(Arc::new(err.into())),
                    }
                }
                .boxed()
                .shared();
                state.starting = Some(starting.clone());
                starting
            }
        };
        starting.await.map_err(own_error)
    }
}

#[async_trait]
impl Sunshine for SunshineHost {
    fn status(&self) -> StreamingToolStatus {
        self.inner.state.lock().current.clone()
    }

    async fn ensure_installed(
        &self,
        on_progress: Option<OnToolProgress>,
    ) -> anyhow::Result<InstalledTool> {
        let inner = &self.inner;
        let before = inner.version();
        let progress: OnToolProgress = {
            let inner = inner.clone();
            Arc::new(move |done, total| {
                let percent = (total > 0).then(|| {
                    let percent = done as f64 / total as f64 * 100.0;
                    (percent + 0.5).floor().min(100.0)
                });
                inner.set_status(StreamingToolStatus {
                    percent,
                    ..tool_status(StreamingToolStatusState::Downloading, None)
                });
                if let Some(on_progress) = &on_progress {
                    on_progress(done, total);
                }
            })
        };
        let result: anyhow::Result<InstalledTool> = async {
            let installed = ensure_github_tool(GithubToolOptions {
                spec: inner.tool.clone().unwrap_or_else(|| SUNSHINE_TOOL.clone()),
                root: inner.tool_root.clone(),
                fetch: inner.fetch.clone(),
                on_progress: Some(progress),
                log: inner.log.clone(),
                required_file: Some(SUNSHINE_EXE.to_string()),
            })
            .await?;
            let exe = find_tool_file(&installed.dir, SUNSHINE_EXE, None).await;
            let alive = {
                let mut state = inner.state.lock();
                state.exe = exe.clone();
                state.alive()
            };
            if exe.is_none() {
                bail!("the Sunshine release has no {SUNSHINE_EXE}");
            }
            inner.set_status(tool_status(
                if alive {
                    StreamingToolStatusState::Running
                } else {
                    StreamingToolStatusState::Installed
                },
                Some(installed.tag.clone()),
            ));
            Ok(installed)
        }
        .await;
        if let Err(err) = &result {
            inner.set_status(error_status(before, err.to_string()));
        }
        result
    }

    async fn configure(&self, config: &SunshineConfig) -> anyhow::Result<()> {
        let inner = &self.inner;
        inner.state.lock().port = config.port.unwrap_or(SUNSHINE_DEFAULT_PORT);
        tokio::fs::create_dir_all(inner.config_dir.join("credentials")).await?;
        tokio::fs::write(&inner.conf_path, sunshine_conf(&inner.config_dir, config)).await?;
        tokio::fs::write(
            inner.config_dir.join("apps.json"),
            sunshine_apps(&config.app_command),
        )
        .await?;
        Ok(())
    }

    async fn ensure_credentials(&self) -> anyhow::Result<()> {
        let inner = &self.inner;
        let pass = inner.load_password().await?;
        let state: Value = read_json(&inner.state_path).await.unwrap_or(Value::Null);
        if credentials_match(&state, SUNSHINE_USER, &pass) {
            return Ok(());
        }
        let path = inner.require_exe().await?;
        if !path_exists(&inner.conf_path).await {
            bail!(t_main("mainStreaming.sunshine.notConfigured", None));
        }
        // The conf path comes first: Sunshine applies it before running the --creds command.
        let result = run_for_exit(
            &inner.spawn,
            &path.to_string_lossy(),
            &[
                inner.conf_path.to_string_lossy().into_owned(),
                "--creds".to_string(),
                SUNSHINE_USER.to_string(),
                pass,
            ],
            SpawnOptions {
                cwd: path.parent().map(Path::to_path_buf),
                ..Default::default()
            },
            CREDS_TIMEOUT_MS,
        )
        .await;
        if result.code != 0 {
            bail!(t_main(
                "mainStreaming.sunshine.loginNotSaved",
                Some(&translate_vars! { "code" => result.code }),
            ));
        }
        inner.log.info("Sunshine: login set");
        // A running Sunshine read the old login at startup.
        if self.running() {
            inner.stop().await;
            inner.start().await?;
        }
        Ok(())
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.inner.start().await
    }

    async fn stop(&self) {
        self.inner.stop().await;
    }

    fn running(&self) -> bool {
        self.inner.state.lock().alive()
    }

    async fn port_in_use(&self) -> bool {
        self.inner.port_in_use().await
    }

    async fn api(
        &self,
        path: &str,
        method: Option<&str>,
        body: Option<Value>,
    ) -> anyhow::Result<Value> {
        self.inner.api(path, method.unwrap_or("GET"), body).await
    }

    async fn pending_pairings(&self) -> anyhow::Result<Vec<PendingPairing>> {
        let res = self.inner.api("/api/pin", "GET", None).await?;
        let pairings = match res.get("pairings") {
            None | Some(Value::Null) => return Ok(Vec::new()),
            Some(Value::Array(pairings)) => pairings,
            Some(_) => bail!("Sunshine /api/pin: unreadable answer"),
        };
        let text = |pairing: &Value, field: &str| match pairing.get(field) {
            None | Some(Value::Null) => String::new(),
            Some(value) => js_string(value),
        };
        Ok(pairings
            .iter()
            .filter_map(|p| {
                Some(PendingPairing {
                    id: p.get("id")?.as_str()?.to_string(),
                    name: text(p, "name"),
                    address: text(p, "address"),
                })
            })
            .collect())
    }

    async fn approve_pairing(&self, options: ApprovePairingOptions) -> anyhow::Result<bool> {
        let ApprovePairingOptions {
            client_address,
            pin,
            name,
            timeout_ms,
            signal,
        } = options;
        if !is_moonlight_pin(&pin) {
            bail!("the pairing PIN must be 4 digits");
        }
        let inner = &self.inner;
        let want = normalize_address(&client_address);
        let label = pairing_label(&name);
        let deadline = (inner.now)() + timeout_ms.unwrap_or(90_000);
        while (inner.now)() < deadline
            && !signal.as_ref().is_some_and(CancellationToken::is_cancelled)
        {
            let found = match self.pending_pairings().await {
                Ok(pairings) => pairings
                    .into_iter()
                    .filter(|p| normalize_address(&p.address) == want)
                    .last(),
                Err(err) => {
                    inner.log.warn(format!("Sunshine: pending pairings: {err}"));
                    None
                }
            };
            if let Some(found) = found {
                let res = inner
                    .api(
                        "/api/pin",
                        "POST",
                        Some(json!({ "pairing_id": found.id, "pin": pin, "name": label })),
                    )
                    .await?;
                let ok = match res.get("status") {
                    Some(Value::Bool(status)) => *status,
                    Some(Value::String(status)) => status == "true",
                    _ => false,
                };
                inner.log.info(format!(
                    "Sunshine: pairing with {want} {}",
                    if ok { "finished" } else { "failed" }
                ));
                return Ok(ok);
            }
            (inner.sleep)(1000).await;
        }
        Ok(false)
    }

    async fn close_app(&self) -> anyhow::Result<()> {
        self.inner
            .api("/api/apps/close", "POST", Some(json!({})))
            .await?;
        Ok(())
    }

    async fn unpair_all(&self) -> anyhow::Result<()> {
        self.inner
            .api("/api/clients/unpair-all", "POST", Some(json!({})))
            .await?;
        Ok(())
    }

    async fn controller_driver_installed(&self) -> bool {
        // `sc query` exits 0 for an existing service (running or not) and 1060 when there is none; no admin needed.
        let result = run_for_exit(
            &self.inner.spawn,
            &system_tool(&["sc.exe"]),
            &["query".to_string(), "ViGEmBus".to_string()],
            SpawnOptions::default(),
            10_000,
        )
        .await;
        result.code == 0
    }

    fn dispose(&self) {
        let inner = &self.inner;
        let runtime = {
            let state = inner.state.lock();
            if state.disposed {
                return;
            }
            Handle::try_current().ok().or_else(|| state.runtime.clone())
        };
        // Told to end before this returns: PlayOut may be about to end itself.
        let _entered = runtime.as_ref().map(Handle::enter);
        let proc = inner.begin_stop();
        inner.state.lock().disposed = true;
        if let (Some(proc), Some(runtime)) = (proc, &runtime) {
            let inner = inner.clone();
            runtime.spawn(async move { inner.finish_stop(proc).await });
        }
    }
}

/// The name a pairing is saved under in Sunshine: at most 128 bytes, not ending in half a character.
fn pairing_label(name: &str) -> String {
    let name = match js_trim(name) {
        "" => SUNSHINE_APP_NAME,
        name => name,
    };
    let bytes = name.as_bytes();
    let label = String::from_utf8_lossy(&bytes[..bytes.len().min(128)]);
    match label.trim_end_matches('\u{FFFD}') {
        "" => SUNSHINE_APP_NAME.to_string(),
        label => label.to_string(),
    }
}
