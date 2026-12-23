// Port of src/main/streaming/sunshine.test.ts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use futures::FutureExt;
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::StreamingToolStatusState;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::DuplexStream;

use super::sunshine::{
    create_sunshine, credentials_match, normalize_address, pinned_sunshine_request, sunshine_apps,
    sunshine_conf, sunshine_ports, ApprovePairingOptions, ProcessOutput, SecretSlot, SpawnFn,
    SpawnOptions, SpawnedProcess, Sunshine, SunshineApiError, SunshineConfig, SunshineDeps,
    SunshineHttpRequest, SunshineHttpResponse, SunshineRequestFn,
};
use super::tls::{ensure_host_certificate, HostCertificate};
use super::upnp::PortProtocol;
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;

/// A process that only ends when it is told to. Its output is open until it is released.
#[derive(Clone)]
struct FakeChild {
    process: ChildProcess,
    /// The writing ends of its output: dropped, the output is closed.
    output: Arc<Mutex<Option<(DuplexStream, DuplexStream)>>>,
}

static NEXT_PID: AtomicU32 = AtomicU32::new(100);

impl FakeChild {
    fn new() -> (Self, SpawnedProcess) {
        let process = ChildProcess::new(Some(NEXT_PID.fetch_add(1, Ordering::Relaxed)));
        let (out_write, out_read) = tokio::io::duplex(1024);
        let (err_write, err_read) = tokio::io::duplex(1024);
        let child = FakeChild {
            process: process.clone(),
            output: Arc::new(Mutex::new(Some((out_write, err_write)))),
        };
        let spawned = SpawnedProcess {
            process,
            stdout: Some(Box::new(out_read) as ProcessOutput),
            stderr: Some(Box::new(err_read) as ProcessOutput),
        };
        (child, spawned)
    }

    fn pid(&self) -> u32 {
        self.process.pid().unwrap()
    }

    /// The process ends while something else still holds its output.
    fn die(&self, code: i32) {
        self.process.emit_exit(Some(code), None);
    }

    /// The output of a process that died closes at last.
    fn release(&self) {
        self.output.lock().take();
    }

    /// The process ends and its output closes.
    fn exit(&self, code: i32) {
        self.die(code);
        self.release();
    }
}

#[derive(Clone)]
struct SpawnCall {
    /// Windows tools by short name ('taskkill', 'sc', 'powershell'); anything else as spawned.
    command: String,
    /// What was actually spawned.
    path: String,
    args: Vec<String>,
    options: SpawnOptions,
    child: FakeChild,
}

type Calls = Arc<Mutex<Vec<SpawnCall>>>;

/// Records every spawn; `on_spawn` decides how a child behaves (it gets the calls so far, the new one last).
fn fake_spawn(
    on_spawn: impl Fn(&SpawnCall, &[SpawnCall]) + Send + Sync + 'static,
) -> (SpawnFn, Calls) {
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    let spawn: SpawnFn = Arc::new(move |command: &str, args: &[String], options| {
        let (child, spawned) = FakeChild::new();
        // Windows tools are spawned by full path (System32); the tests name them by their short name.
        let system = command
            .replace('\\', "/")
            .to_lowercase()
            .contains("/system32/");
        let call = SpawnCall {
            command: if system {
                Path::new(command)
                    .file_stem()
                    .unwrap()
                    .to_string_lossy()
                    .to_lowercase()
            } else {
                command.to_string()
            },
            path: command.to_string(),
            args: args.to_vec(),
            options,
            child,
        };
        let all = {
            let mut calls = seen.lock();
            calls.push(call.clone());
            calls.clone()
        };
        on_spawn(&call, &all);
        Ok(spawned)
    });
    (spawn, calls)
}

/// Every child keeps running.
fn idle_spawn() -> (SpawnFn, Calls) {
    fake_spawn(|_, _| {})
}

/// taskkill ends the child it names.
fn killable_spawn() -> (SpawnFn, Calls) {
    fake_spawn(|call, calls| {
        if call.command == "taskkill" {
            let pid: u32 = call.args.last().unwrap().parse().unwrap();
            if let Some(target) = calls.iter().find(|c| c.child.pid() == pid) {
                target.child.exit(1);
            }
        }
    })
}

/// A Sunshine folder with a release installed.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    exe: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let dir = root.join("app").join("v1").join("Sunshine");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("sunshine.exe");
        std::fs::write(&exe, "").unwrap();
        std::fs::write(
            root.join("app").join("installed.json"),
            json!({ "tag": "v1" }).to_string(),
        )
        .unwrap();
        Fixture {
            _temp: temp,
            root,
            exe,
        }
    }

    fn exe(&self) -> String {
        self.exe.to_string_lossy().into_owned()
    }

    fn config_file(&self, name: &str) -> PathBuf {
        self.root.join("config").join(name)
    }

    /// The fakes every test starts from; a test replaces what it looks at.
    fn deps(&self) -> SunshineDeps {
        SunshineDeps {
            spawn: Some(idle_spawn().0),
            request: Some(answers(200, r#"{"apps":[]}"#)),
            probe_port: Some(Arc::new(|_| async { false }.boxed())),
            own_processes: Some(Arc::new(|_| async { Ok(Vec::new()) }.boxed())),
            sleep: Some(Arc::new(|_| async {}.boxed())),
            ..SunshineDeps::new(&self.root, Logger::silent())
        }
    }
}

/// Every request gets this answer.
fn answers(status: u16, body: &str) -> SunshineRequestFn {
    let answer = SunshineHttpResponse {
        status,
        body: body.to_string(),
    };
    Arc::new(move |_| {
        let answer = answer.clone();
        async move { Ok(answer) }.boxed()
    })
}

/// A saved password, and what is saved over it.
#[derive(Default)]
struct FakeSecret {
    saved: Option<String>,
    stored: Mutex<Vec<String>>,
}

impl FakeSecret {
    fn holding(password: &str) -> Arc<Self> {
        Arc::new(FakeSecret {
            saved: Some(password.to_string()),
            stored: Mutex::default(),
        })
    }
}

#[async_trait]
impl SecretSlot for FakeSecret {
    async fn get(&self) -> anyhow::Result<Option<String>> {
        Ok(self.saved.clone())
    }

    async fn set(&self, value: &str) -> anyhow::Result<()> {
        self.stored.lock().push(value.to_string());
        Ok(())
    }
}

fn config() -> SunshineConfig {
    SunshineConfig {
        name: "Den PC".to_string(),
        port: None,
        app_command: r#""C:\PlayOut\PlayOut.exe" --stream-launch"#.to_string(),
    }
}

/// Let every task that can go on do so (the clock may be paused: nothing here waits for a timer).
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

/// Move the paused clock on by `ms`, and let what was due happen. One tick more than asked: tokio rounds a timer up to
/// its next whole millisecond, and the clock was paused somewhere inside one.
async fn pass(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms + 1)).await;
    settle().await;
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting: {what}");
}

fn salted(password: &str, salt: &str) -> String {
    hex::encode(Sha256::digest(format!("{password}{salt}")))
}

// --- config files ---

#[test]
fn config_files_absolute_paths_local_only_web_ui_no_tray_and_no_upnp_of_its_own() {
    let dir = Path::new("C:\\cfg");
    let conf = sunshine_conf(
        dir,
        &SunshineConfig {
            name: "Bad\r\nname = x".to_string(),
            ..config()
        },
    );
    let path = |parts: &[&str]| {
        let mut path = dir.to_path_buf();
        path.extend(parts);
        path.to_string_lossy().into_owned()
    };
    if cfg!(windows) {
        assert_eq!(
            path(&["credentials", "cakey.pem"]),
            "C:\\cfg\\credentials\\cakey.pem"
        );
    }
    for line in [
        "sunshine_name = Bad  name   x\r\n".to_string(),
        format!("file_apps = {}", path(&["apps.json"])),
        format!("credentials_file = {}", path(&["sunshine_state.json"])),
        format!("file_state = {}", path(&["sunshine_state.json"])),
        format!("log_path = {}", path(&["sunshine.log"])),
        format!("pkey = {}", path(&["credentials", "cakey.pem"])),
        format!("cert = {}", path(&["credentials", "cacert.pem"])),
        "origin_web_ui_allowed = pc".to_string(),
        "system_tray = disabled".to_string(),
        // PlayOut forwards Sunshine's ports itself: Sunshine's own mappings would outlive its forced stop.
        "upnp = disabled".to_string(),
        "port = 47989".to_string(),
    ] {
        assert!(conf.contains(&line), "{line}\n{conf}");
    }
    let other = sunshine_conf(
        dir,
        &SunshineConfig {
            port: Some(50000),
            ..config()
        },
    );
    assert!(other.contains("port = 50000"));
}

#[test]
fn config_files_lists_sunshines_stream_ports_for_the_router() {
    assert_eq!(
        sunshine_ports(47989),
        [
            (PortProtocol::Tcp, 47984),
            (PortProtocol::Tcp, 47989),
            (PortProtocol::Tcp, 48010),
            (PortProtocol::Udp, 47998),
            (PortProtocol::Udp, 47999),
            (PortProtocol::Udp, 48000),
        ]
    );
}

#[test]
fn config_files_offers_the_single_playout_app_that_waits_for_the_game() {
    let apps: Value = serde_json::from_str(&sunshine_apps(r#""x.exe" --stream-launch"#)).unwrap();
    assert_eq!(
        apps,
        json!({
            "env": {},
            "apps": [
                {
                    "name": "PlayOut",
                    "cmd": "\"x.exe\" --stream-launch",
                    "auto-detach": false,
                    "wait-all": true,
                    "exit-timeout": 5
                }
            ]
        })
    );
}

#[tokio::test]
async fn config_files_configure_writes_both_files_into_the_config_folder() {
    let f = Fixture::new();
    create_sunshine(f.deps())
        .configure(&config())
        .await
        .unwrap();
    let conf = std::fs::read_to_string(f.config_file("sunshine.conf")).unwrap();
    let apps_path = f.config_file("apps.json");
    assert!(conf.contains(&format!("file_apps = {}", apps_path.display())));
    let apps: Value = serde_json::from_slice(&std::fs::read(apps_path).unwrap()).unwrap();
    assert_eq!(apps["apps"][0]["cmd"], json!(config().app_command));
}

// --- helpers ---

#[test]
fn helpers_normalizes_the_addresses_sunshine_and_node_report() {
    assert_eq!(normalize_address("::ffff:192.168.1.20"), "192.168.1.20");
    assert_eq!(normalize_address("192.168.1.20:5555"), "192.168.1.20");
    assert_eq!(normalize_address("[FE80::1]:47989"), "fe80::1");
    assert_eq!(normalize_address(" 10.0.0.2 "), "10.0.0.2");
}

#[test]
fn helpers_checks_a_stored_login_against_its_salted_hash() {
    let salt = "abcdefghijklmnop";
    let state = json!({
        "username": "playout",
        "salt": salt,
        "password": salted("secret", salt).to_uppercase()
    });
    assert!(credentials_match(&state, "playout", "secret"));
    assert!(!credentials_match(&state, "playout", "other"));
    assert!(!credentials_match(&state, "admin", "secret"));
    assert!(!credentials_match(&Value::Null, "playout", "secret"));
}

// --- credentials ---

#[tokio::test]
async fn credentials_sets_the_login_with_creds_after_the_conf_path_and_keeps_the_password() {
    let f = Fixture::new();
    let secret = Arc::new(FakeSecret::default());
    let (spawn, calls) = fake_spawn(|call, _| call.child.exit(0));
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        secret: Some(secret.clone()),
        ..f.deps()
    });
    s.configure(&config()).await.unwrap();
    s.ensure_credentials().await.unwrap();
    let stored = secret.stored.lock().clone();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].len(), 48);
    assert!(stored[0]
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    let call = calls.lock()[0].clone();
    assert_eq!(call.command, f.exe());
    assert_eq!(
        call.args,
        [
            f.config_file("sunshine.conf")
                .to_string_lossy()
                .into_owned(),
            "--creds".to_string(),
            "playout".to_string(),
            stored[0].clone(),
        ]
    );
}

#[tokio::test]
async fn credentials_skips_creds_when_the_state_file_already_holds_the_login() {
    let f = Fixture::new();
    let salt = "0123456789abcdef";
    std::fs::create_dir_all(f.root.join("config")).unwrap();
    std::fs::write(
        f.config_file("sunshine_state.json"),
        json!({ "username": "playout", "salt": salt, "password": salted("pw", salt) }).to_string(),
    )
    .unwrap();
    let (spawn, calls) = idle_spawn();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        secret: Some(FakeSecret::holding("pw")),
        ..f.deps()
    });
    s.ensure_credentials().await.unwrap();
    assert_eq!(calls.lock().len(), 0);
}

#[tokio::test]
async fn credentials_reports_a_failed_creds() {
    let f = Fixture::new();
    let (spawn, _) = fake_spawn(|call, _| call.child.exit(3));
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        ..f.deps()
    });
    s.configure(&config()).await.unwrap();
    let err = s.ensure_credentials().await.unwrap_err().to_string();
    assert!(err.contains("exit 3"), "{err}");
}

// --- running Sunshine ---

#[tokio::test]
async fn running_starts_it_hidden_with_the_conf_and_waits_for_the_api() {
    let f = Fixture::new();
    let (spawn, calls) = idle_spawn();
    let statuses: Arc<Mutex<Vec<StreamingToolStatusState>>> = Arc::default();
    let seen = statuses.clone();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        on_status: Some(Arc::new(move |status| seen.lock().push(status.state))),
        ..f.deps()
    });
    s.configure(&config()).await.unwrap();
    s.start().await.unwrap();
    let call = calls.lock()[0].clone();
    assert_eq!(call.command, f.exe());
    assert_eq!(
        call.args,
        [f.config_file("sunshine.conf")
            .to_string_lossy()
            .into_owned()]
    );
    assert!(call.options.windows_hide);
    assert_eq!(call.options.cwd.as_deref(), f.exe.parent());
    assert!(s.running());
    assert_eq!(s.status().state, StreamingToolStatusState::Running);
    assert_eq!(s.status().version.as_deref(), Some("v1"));
    assert!(statuses.lock().contains(&StreamingToolStatusState::Running));
    s.start().await.unwrap();
    assert_eq!(calls.lock().len(), 1);
}

#[tokio::test]
async fn running_refuses_to_start_beside_another_sunshine() {
    let f = Fixture::new();
    let ports: Arc<Mutex<Vec<i64>>> = Arc::default();
    let seen = ports.clone();
    let s = create_sunshine(SunshineDeps {
        probe_port: Some(Arc::new(move |port| {
            seen.lock().push(port);
            async move { port == 47990 }.boxed()
        })),
        ..f.deps()
    });
    let err = s.start().await.unwrap_err().to_string();
    assert!(err.contains("another copy of Sunshine"), "{err}");
    let mut ports = ports.lock().clone();
    ports.sort_unstable();
    assert_eq!(ports, [47989, 47990]);
}

#[tokio::test]
async fn running_ends_a_sunshine_an_earlier_playout_left_running_then_starts_its_own() {
    let f = Fixture::new();
    let orphan_alive = Arc::new(AtomicBool::new(true));
    let dirs: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let killed = orphan_alive.clone();
    let (spawn, calls) = fake_spawn(move |call, _| {
        if call.command == "taskkill" {
            if call.args.last().map(String::as_str) == Some("4242") {
                killed.store(false, Ordering::SeqCst);
            }
            call.child.exit(0);
        }
    });
    let (probed, listed, seen) = (orphan_alive.clone(), orphan_alive, dirs.clone());
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        probe_port: Some(Arc::new(move |_| {
            let alive = probed.load(Ordering::SeqCst);
            async move { alive }.boxed()
        })),
        own_processes: Some(Arc::new(move |dir| {
            seen.lock().push(dir.to_path_buf());
            let alive = listed.load(Ordering::SeqCst);
            async move { Ok(if alive { vec![4242] } else { Vec::new() }) }.boxed()
        })),
        ..f.deps()
    });
    s.start().await.unwrap();
    assert_eq!(*dirs.lock(), [f.root.join("app")]);
    let calls = calls.lock().clone();
    let commands: Vec<&str> = calls.iter().map(|c| c.command.as_str()).collect();
    assert_eq!(commands, ["taskkill", f.exe().as_str()]);
    assert_eq!(calls[0].args, ["/T", "/F", "/PID", "4242"]);
    assert!(s.running());
}

#[tokio::test]
async fn running_shares_one_start_between_overlapping_callers() {
    let f = Fixture::new();
    let (spawn, calls) = idle_spawn();
    let answer = Arc::new(tokio::sync::Notify::new());
    let first = AtomicBool::new(true);
    let hold = answer.clone();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        request: Some(Arc::new(move |_| {
            // The first readiness check hangs until both starts are under way.
            let wait = first.swap(false, Ordering::SeqCst);
            let hold = hold.clone();
            async move {
                if wait {
                    hold.notified().await;
                }
                Ok(SunshineHttpResponse {
                    status: 200,
                    body: "{}".to_string(),
                })
            }
            .boxed()
        })),
        ..f.deps()
    });
    let start = |s: &Arc<dyn Sunshine>| {
        let s = s.clone();
        tokio::spawn(async move { s.start().await })
    };
    let (a, b) = (start(&s), start(&s));
    until("the first launch", || calls.lock().len() == 1).await;
    answer.notify_one();
    a.await.unwrap().unwrap();
    b.await.unwrap().unwrap();
    let exe = f.exe();
    let launches = calls.lock().iter().filter(|c| c.command == exe).count();
    assert_eq!(launches, 1);
    assert!(s.running());
}

#[tokio::test]
async fn running_fails_the_start_when_sunshine_refuses_the_login() {
    let f = Fixture::new();
    let (spawn, _) = killable_spawn();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        request: Some(answers(401, "")),
        ..f.deps()
    });
    let err = s.start().await.unwrap_err();
    assert!(err.downcast_ref::<SunshineApiError>().is_some(), "{err}");
    assert!(!s.running());
    assert_eq!(s.status().state, StreamingToolStatusState::Error);
}

#[tokio::test]
async fn running_restarts_it_when_it_dies_and_stops_the_whole_tree_on_stop() {
    let f = Fixture::new();
    let (spawn, calls) = killable_spawn();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        ..f.deps()
    });
    s.start().await.unwrap();
    tokio::time::pause();
    let first = calls.lock()[0].child.clone();
    first.exit(5);
    assert!(!s.running());
    settle().await;
    // Not before its delay is over.
    pass(990).await;
    assert_eq!(calls.lock().len(), 1);
    pass(10).await;
    assert_eq!(calls.lock().len(), 2);
    assert!(s.running());
    tokio::time::resume();
    s.stop().await;
    let calls = calls.lock().clone();
    let kill = calls.iter().find(|c| c.command == "taskkill").unwrap();
    let pid = calls[1].child.pid().to_string();
    assert_eq!(kill.args, ["/T", "/F", "/PID", pid.as_str()]);
    assert!(!s.running());
    assert_eq!(s.status().state, StreamingToolStatusState::Installed);
}

/// A Sunshine that counts how often it told its owner that it closed.
fn counting_exits(f: &Fixture) -> (Arc<dyn Sunshine>, Calls, Arc<AtomicUsize>) {
    let (spawn, calls) = killable_spawn();
    let exits = Arc::new(AtomicUsize::new(0));
    let seen = exits.clone();
    let s = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        on_exit: Some(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        })),
        ..f.deps()
    });
    (s, calls, exits)
}

#[tokio::test]
async fn running_tells_its_owner_when_it_closed_on_its_own_not_when_it_was_stopped() {
    let f = Fixture::new();
    let (s, calls, exits) = counting_exits(&f);
    let exits = || exits.load(Ordering::SeqCst);
    s.start().await.unwrap();
    assert_eq!(exits(), 0);
    tokio::time::pause();
    let first = calls.lock()[0].child.clone();
    first.exit(5);
    settle().await;
    assert_eq!(exits(), 1);
    pass(1000).await;
    assert!(s.running());
    tokio::time::resume();
    s.stop().await;
    assert!(!s.running());
    assert_eq!(exits(), 1);
}

#[tokio::test]
async fn running_tells_its_owner_as_soon_as_the_process_ends_while_its_app_still_holds_the_output_open(
) {
    let f = Fixture::new();
    let (s, calls, exits) = counting_exits(&f);
    let exits = || exits.load(Ordering::SeqCst);
    s.start().await.unwrap();
    tokio::time::pause();
    let first = calls.lock()[0].child.clone();
    first.die(5);
    settle().await;
    assert_eq!(exits(), 1);
    assert!(!s.running());
    // The restart does not wait for the output either; when that closes at last, nothing happens a second time.
    pass(1000).await;
    assert_eq!(calls.lock().len(), 2);
    assert!(s.running());
    first.release();
    settle().await;
    assert_eq!(exits(), 1);
    pass(60_000).await;
    assert_eq!(calls.lock().len(), 2);
    assert!(s.running());
    tokio::time::resume();
    s.stop().await;
    assert_eq!(exits(), 1);
}

// --- web API ---

#[tokio::test]
async fn web_api_uses_basic_auth_on_port_plus_1_and_sends_json_on_post() {
    let f = Fixture::new();
    let seen: Arc<Mutex<Vec<SunshineHttpRequest>>> = Arc::default();
    let requests = seen.clone();
    let s = create_sunshine(SunshineDeps {
        secret: Some(FakeSecret::holding("pw")),
        request: Some(Arc::new(move |req| {
            requests.lock().push(req);
            async {
                Ok(SunshineHttpResponse {
                    status: 200,
                    body: String::new(),
                })
            }
            .boxed()
        })),
        ..f.deps()
    });
    s.configure(&SunshineConfig {
        port: Some(50000),
        ..config()
    })
    .await
    .unwrap();
    s.close_app().await.unwrap();
    let req = seen.lock()[0].clone();
    assert_eq!(req.url, "https://127.0.0.1:50001/api/apps/close");
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.headers["Authorization"],
        format!("Basic {}", STANDARD.encode("playout:pw"))
    );
    assert_eq!(req.headers["Content-Type"], "application/json");
    assert!(!req.headers.contains_key("Origin"));
    assert_eq!(req.body.as_deref(), Some("{}"));
}

/// Not in the TS tests: `JSON.stringify(body ?? {})` sends an empty object for a null body too.
#[tokio::test]
async fn web_api_sends_an_empty_object_for_a_missing_or_null_body() {
    let f = Fixture::new();
    let bodies: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let seen = bodies.clone();
    let s = create_sunshine(SunshineDeps {
        request: Some(Arc::new(move |req| {
            seen.lock().push(req.body);
            async { Ok(SunshineHttpResponse::default()) }.boxed()
        })),
        ..f.deps()
    });
    // The default answer has status 0, an error: only what was sent matters here.
    for (method, body) in [
        (None, None),
        (Some("POST"), None),
        (Some("POST"), Some(Value::Null)),
    ] {
        let _ = s.api("/api/x", method, body).await;
    }
    let empty = Some("{}".to_string());
    assert_eq!(*bodies.lock(), [None, empty.clone(), empty]);
}

#[tokio::test]
async fn web_api_hands_sunshines_certificate_to_the_request_once_it_exists() {
    let f = Fixture::new();
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let pins = seen.clone();
    let s = create_sunshine(SunshineDeps {
        request: Some(Arc::new(move |req| {
            pins.lock().push(req.pinned_cert_pem);
            async {
                Ok(SunshineHttpResponse {
                    status: 200,
                    body: String::new(),
                })
            }
            .boxed()
        })),
        ..f.deps()
    });
    s.api("/api/apps", None, None).await.unwrap();
    let credentials = f.config_file("credentials");
    std::fs::create_dir_all(&credentials).unwrap();
    std::fs::write(credentials.join("cacert.pem"), "PEM").unwrap();
    s.api("/api/apps", None, None).await.unwrap();
    assert_eq!(*seen.lock(), [None, Some("PEM".to_string())]);
}

#[tokio::test]
async fn web_api_turns_http_errors_into_sunshine_api_error() {
    let f = Fixture::new();
    let s = create_sunshine(SunshineDeps {
        request: Some(answers(500, "boom")),
        ..f.deps()
    });
    let err = s.api("/api/apps", None, None).await.unwrap_err();
    let api = err.downcast_ref::<SunshineApiError>().unwrap();
    assert_eq!((api.status, api.body.as_str()), (500, "boom"));
}

#[tokio::test]
async fn web_api_approves_the_pending_pairing_from_the_client_address_with_the_pin() {
    let f = Fixture::new();
    let polls = Arc::new(AtomicUsize::new(0));
    let posts: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (polled, posted) = (polls.clone(), posts.clone());
    let s = create_sunshine(SunshineDeps {
        request: Some(Arc::new(move |req| {
            let body = if req.method == "GET" {
                let other = json!({ "id": "other", "name": "x", "address": "10.0.0.9" });
                let mut pairings = vec![other];
                if polled.fetch_add(1, Ordering::SeqCst) + 1 >= 3 {
                    pairings.push(json!({
                        "id": "a".repeat(32),
                        "name": "y",
                        "address": "::ffff:192.168.1.20"
                    }));
                }
                json!({ "pairings": pairings }).to_string()
            } else {
                posted
                    .lock()
                    .push(serde_json::from_str(req.body.as_deref().unwrap()).unwrap());
                r#"{"status":true}"#.to_string()
            };
            async move { Ok(SunshineHttpResponse { status: 200, body }) }.boxed()
        })),
        ..f.deps()
    });
    let ok = s
        .approve_pairing(ApprovePairingOptions {
            client_address: "192.168.1.20".to_string(),
            pin: "0420".to_string(),
            name: "Laptop".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ok);
    assert_eq!(polls.load(Ordering::SeqCst), 3);
    assert_eq!(
        *posts.lock(),
        [json!({ "pairing_id": "a".repeat(32), "pin": "0420", "name": "Laptop" })]
    );
}

#[tokio::test]
async fn web_api_gives_up_when_no_pairing_request_arrives_in_time() {
    let f = Fixture::new();
    let t = Arc::new(AtomicI64::new(0));
    let (clock, slept) = (t.clone(), t);
    let s = create_sunshine(SunshineDeps {
        now: Some(Arc::new(move || clock.load(Ordering::SeqCst))),
        sleep: Some(Arc::new(move |ms| {
            slept.fetch_add(ms as i64, Ordering::SeqCst);
            async {}.boxed()
        })),
        request: Some(answers(200, r#"{"pairings":[]}"#)),
        ..f.deps()
    });
    let options = |pin: &str| ApprovePairingOptions {
        client_address: "1.2.3.4".to_string(),
        pin: pin.to_string(),
        name: "x".to_string(),
        timeout_ms: Some(5000),
        signal: None,
    };
    assert!(!s.approve_pairing(options("1111")).await.unwrap());
    let err = s
        .approve_pairing(ApprovePairingOptions {
            timeout_ms: None,
            ..options("12a4")
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("4 digits"), "{err}");
}

// --- controller driver ---

#[tokio::test]
async fn controller_driver_asks_sc_exe_whether_the_vigembus_service_exists() {
    let f = Fixture::new();
    let (spawn, calls) = fake_spawn(|call, _| call.child.exit(0));
    let yes = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        ..f.deps()
    });
    assert!(yes.controller_driver_installed().await);
    let call = calls.lock()[0].clone();
    assert_eq!(call.command, "sc");
    assert_eq!(call.args, ["query", "ViGEmBus"]);
    // By full path: a bare name would be looked up in the current folder first.
    if cfg!(windows) {
        assert!(Path::new(&call.path).is_absolute());
    }
    assert!(call
        .path
        .replace('\\', "/")
        .to_lowercase()
        .ends_with("/system32/sc.exe"));
    let (spawn, _) = fake_spawn(|call, _| call.child.exit(1060));
    let no = create_sunshine(SunshineDeps {
        spawn: Some(spawn),
        ..f.deps()
    });
    assert!(!no.controller_driver_installed().await);
}

// --- pinned request ---

/// PORT-NOTE: the TS made these with the `selfsigned` package; the host's own certificate maker serves as well.
async fn make_cert() -> HostCertificate {
    let temp = tempfile::tempdir().unwrap();
    ensure_host_certificate(temp.path()).await.unwrap()
}

#[tokio::test]
async fn pinned_request_sends_the_request_only_to_the_server_holding_the_pinned_certificate() {
    let (mine, other) = tokio::join!(make_cert(), make_cert());
    let received: Arc<Mutex<Vec<String>>> = Arc::default();

    // rustls marks it deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from_pem_slice(mine.cert.as_bytes()).unwrap()],
            PrivateKeyDer::from_pem_slice(mine.key.as_bytes()).unwrap(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = received.clone();
    let server = tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, seen) = (acceptor.clone(), seen.clone());
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let authorization = req
                        .headers()
                        .get("authorization")
                        .map(|v| v.to_str().unwrap().to_string());
                    seen.lock().push(authorization.unwrap_or_default());
                    async {
                        Ok::<_, std::convert::Infallible>(hyper::Response::new(Full::new(
                            Bytes::from_static(br#"{"ok":true}"#),
                        )))
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(tls), service)
                    .await;
            });
        }
    });

    let request = |pinned_cert_pem: Option<&str>| {
        pinned_sunshine_request(SunshineHttpRequest {
            method: "GET".to_string(),
            url: format!("https://127.0.0.1:{port}/api/apps"),
            headers: IndexMap::from([("Authorization".to_string(), "Basic secret".to_string())]),
            body: None,
            timeout_ms: 5000,
            pinned_cert_pem: pinned_cert_pem.map(str::to_string),
        })
    };
    assert_eq!(
        request(Some(&mine.cert)).await.unwrap(),
        SunshineHttpResponse {
            status: 200,
            body: r#"{"ok":true}"#.to_string()
        }
    );
    let err = request(Some(&other.cert)).await.unwrap_err().to_string();
    assert!(err.contains("certificate mismatch"), "{err}");
    let err = request(None).await.unwrap_err().to_string();
    assert!(err.contains("not there yet"), "{err}");
    assert_eq!(*received.lock(), ["Basic secret"]);
    server.abort();
}
