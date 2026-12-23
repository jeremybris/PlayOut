use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::memory::{MemoryStep, MemoryStepState};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::{JoinHandle, JoinSet};

use super::helper::protocol::{
    HelperMemoryBusyError, LineDecoder, MemoryTrimOptions, HELPER_MEMORY_BUSY,
};
use super::helper_client::{
    create_helper_client, not_running_message, HelperClient, HelperClientDeps, HelperSetResult,
    RtssRestoreResult, RtssSelfResult,
};
use crate::logger::Logger;

const SID: &str = "S-1-5-21-1-2-3-1001";

static N: AtomicU32 = AtomicU32::new(0);

fn pipe_path() -> String {
    let n = N.fetch_add(1, Ordering::SeqCst) + 1;
    let pid = std::process::id();
    if cfg!(windows) {
        format!(r"\\.\pipe\playout-test-{pid}-{n}")
    } else {
        std::env::temp_dir()
            .join(format!("playout-test-{pid}-{n}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

/// What a fake helper does with one request.
enum Reply {
    /// Stay silent (TS `undefined`).
    Silent,
    /// Hang up (TS `'close'`).
    Close,
    Json(Value),
}

type Answer = Arc<dyn Fn(&Value) -> Reply + Send + Sync>;
type Requests = Arc<Mutex<Vec<Value>>>;

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
    answer: Answer,
    requests: Requests,
) {
    let mut d = LineDecoder::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = match socket.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let Ok(lines) = d.push(&buf[..n]) else { return };
        for line in lines {
            let req: Value = serde_json::from_str(&line).expect("a JSON request");
            requests.lock().push(req.clone());
            match answer(&req) {
                Reply::Close => return,
                Reply::Silent => {}
                Reply::Json(a) => {
                    if socket.write_all(format!("{a}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// A fake helper: answers each request line with `answer(request)`. Stops listening (and hangs up) when dropped.
struct FakeHelper {
    requests: Requests,
    task: JoinHandle<()>,
    #[allow(dead_code)]
    path: String,
}

impl FakeHelper {
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().clone()
    }

    fn ops(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| r["op"].as_str().unwrap_or("").to_string())
            .collect()
    }
}

impl Drop for FakeHelper {
    fn drop(&mut self) {
        self.task.abort();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
async fn fake_helper(
    path: &str,
    answer: impl Fn(&Value) -> Reply + Send + Sync + 'static,
) -> FakeHelper {
    use tokio::net::windows::named_pipe::ServerOptions;
    let answer: Answer = Arc::new(answer);
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(path)
        .expect("the test pipe");
    let task = {
        let requests = requests.clone();
        let path = path.to_string();
        tokio::spawn(async move {
            let mut sockets = JoinSet::new();
            loop {
                if server.connect().await.is_err() {
                    return;
                }
                let Ok(next) = ServerOptions::new().create(&path) else {
                    return;
                };
                let socket = std::mem::replace(&mut server, next);
                sockets.spawn(serve(socket, answer.clone(), requests.clone()));
            }
        })
    };
    FakeHelper {
        requests,
        task,
        path: path.to_string(),
    }
}

#[cfg(unix)]
async fn fake_helper(
    path: &str,
    answer: impl Fn(&Value) -> Reply + Send + Sync + 'static,
) -> FakeHelper {
    let answer: Answer = Arc::new(answer);
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::UnixListener::bind(path).expect("the test socket");
    let task = {
        let requests = requests.clone();
        tokio::spawn(async move {
            let mut sockets = JoinSet::new();
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                sockets.spawn(serve(socket, answer.clone(), requests.clone()));
            }
        })
    };
    FakeHelper {
        requests,
        task,
        path: path.to_string(),
    }
}

fn deps(path: &str) -> HelperClientDeps {
    HelperClientDeps {
        sid: SID.to_string(),
        log: Logger::silent(),
        pipe_path: Some(path.to_string()),
        ..Default::default()
    }
}

fn client(deps: HelperClientDeps) -> Arc<dyn HelperClient> {
    create_helper_client(deps).expect("a client")
}

fn message<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("it did not fail"),
        Err(err) => err.to_string(),
    }
}

// --- helper client ---

#[tokio::test]
async fn sends_requests_one_at_a_time_and_parses_the_answers() {
    let path = pipe_path();
    let helper = fake_helper(&path, |req| {
        Reply::Json(match req["op"].as_str() {
            Some("info") => json!({
                "ok": true,
                "method": "intel-msr",
                "cpu": "Test CPU",
                "minWatts": 5,
                "maxWatts": 45,
                "version": 1
            }),
            Some("set") => {
                json!({ "ok": true, "watts": req["watts"], "boostWatts": req["boostWatts"] })
            }
            _ => json!({ "ok": true }),
        })
    })
    .await;
    let c = client(deps(&path));
    let (info, set, restore) = tokio::join!(c.info(), c.set(Some(15.0), Some(25.0)), c.restore());
    let info = info.unwrap();
    assert_eq!(info.method.map(|m| m.as_str()), Some("intel-msr"));
    assert_eq!(info.min_watts, Some(5.0));
    assert_eq!(info.max_watts, Some(45.0));
    assert_eq!(
        set.unwrap(),
        HelperSetResult {
            watts: Some(15.0),
            boost_watts: Some(25.0)
        }
    );
    restore.unwrap();
    assert_eq!(helper.ops(), vec!["info", "set", "restore"]);
    c.close();
}

#[tokio::test]
async fn starts_reads_and_stops_frame_rate_measuring_protocol_2_sending_only_clean_pids() {
    let path = pipe_path();
    let helper = fake_helper(&path, |req| {
        Reply::Json(if req["op"] == "fps" {
            json!({ "ok": true, "fps": 58.7, "frameTimeMs": 17.04, "pid": 4242, "frames": 88, "running": true })
        } else {
            json!({ "ok": true })
        })
    })
    .await;
    let c = client(deps(&path));
    // PORT-NOTE: the TS list also had 1.5 (dropped as not whole); pids are whole numbers here.
    c.fps_start(&[4242, 4242, 0, 3, 9001]).await.unwrap();
    let r = c.fps().await.unwrap();
    assert_eq!(r.fps, Some(58.7));
    assert_eq!(r.frame_time_ms, Some(17.04));
    assert_eq!(r.pid.map(|p| p as i64), Some(4242));
    assert_eq!(r.frames.map(|f| f as f64), Some(88.0));
    assert!(r.running);
    c.fps_stop().await.unwrap();
    assert_eq!(
        Value::Array(helper.requests()),
        json!([
            { "op": "fpsStart", "pids": [4242, 9001] },
            { "op": "fps" },
            { "op": "fpsStop" }
        ])
    );
    assert!(message(c.fps_start(&[0, 2]).await).contains("No processes"));
    c.close();
}

#[tokio::test]
async fn writes_rivatuner_profiles_protocol_3_checking_names_and_limits_before_sending() {
    let path = pipe_path();
    let helper = fake_helper(&path, |req| {
        Reply::Json(match req["op"].as_str() {
            Some("rtssLimit") => json!({
                "ok": true,
                "exe": req["exe"],
                "fps": req["fps"],
                "created": req["fps"] != 0
            }),
            Some("rtssSelf") => json!({ "ok": true, "changed": true }),
            Some("rtssRestore") => json!({ "ok": true, "restored": 2 }),
            _ => json!({ "ok": false, "error": "Unknown request." }),
        })
    })
    .await;
    let c = client(deps(&path));
    let r = c.rtss_limit("JWE3.exe", 60).await.unwrap();
    assert_eq!(
        (r.exe.as_str(), r.fps as i64, r.created),
        ("JWE3.exe", 60, true)
    );
    let r = c.rtss_limit("JWE3.exe", 0).await.unwrap();
    assert_eq!(
        (r.exe.as_str(), r.fps as i64, r.created),
        ("JWE3.exe", 0, false)
    );
    assert_eq!(
        c.rtss_self("PlayOut.exe").await.unwrap(),
        RtssSelfResult { changed: true }
    );
    assert!(message(c.rtss_limit("Global", 60).await).contains("Not a program name"));
    assert!(message(c.rtss_limit("Game.exe", 2000).await).contains("Not a frame rate limit"));
    assert!(message(c.rtss_self("a/b.exe").await).contains("Not a program name"));
    assert_eq!(
        c.rtss_restore().await.unwrap(),
        RtssRestoreResult { restored: 2 }
    );
    assert_eq!(
        Value::Array(helper.requests()),
        json!([
            { "op": "rtssLimit", "exe": "JWE3.exe", "fps": 60 },
            { "op": "rtssLimit", "exe": "JWE3.exe", "fps": 0 },
            { "op": "rtssSelf", "exe": "PlayOut.exe" },
            { "op": "rtssRestore" }
        ])
    );
    c.close();
}

#[tokio::test]
async fn starts_a_memory_cleanup_protocol_4_and_asks_for_its_result_until_it_has_ended() {
    let path = pipe_path();
    let polls = Arc::new(AtomicUsize::new(0));
    let steps = json!({
        "workingSets": { "state": "done", "trimmed": 12, "denied": 4, "skipped": 1, "gone": 0, "ms": 412 },
        "modifiedList": { "state": "done", "ms": 1830 },
        // No time for this one (as a helper from before timings answers): the result is taken all the same.
        "lowPriorityStandby": { "state": "done" },
        "standby": { "state": "skipped", "detail": "not asked for" },
        "combine": { "state": "failed", "detail": "not supported", "ms": 3 },
        "totalMs": 2250
    });
    let helper = {
        let polls = polls.clone();
        fake_helper(&path, move |req| {
            Reply::Json(match req["op"].as_str() {
                Some("memTrim") => json!({ "ok": true, "id": 3 }),
                Some("memResult") => {
                    if polls.fetch_add(1, Ordering::SeqCst) + 1 < 3 {
                        json!({ "ok": true, "id": 3, "running": true })
                    } else {
                        json!({ "ok": true, "id": 3, "running": false, "steps": steps })
                    }
                }
                // The pipe keeps answering other requests while the cleanup runs.
                Some("fps") => json!({ "ok": true, "fps": 60, "running": true }),
                _ => json!({ "ok": false, "error": "Unknown request." }),
            })
        })
        .await
    };
    let c = client(HelperClientDeps {
        memory_poll_ms: Some(5),
        ..deps(&path)
    });
    let options = MemoryTrimOptions {
        shell: true,
        purge_below_mb: 2048.0,
        created_before: 1_700_000_000_000,
    };
    let (result, fps) = tokio::join!(c.memory_trim(&[1234, 1234, 5678], &options, None), c.fps());
    let result = result.unwrap();
    assert_eq!(fps.unwrap().fps, Some(60.0));
    assert_eq!(
        (
            result.counts.trimmed as i64,
            result.counts.denied as i64,
            result.counts.skipped as i64,
            result.counts.gone as i64
        ),
        (12, 4, 1, 0)
    );
    assert_eq!(
        result.steps.standby,
        Some(MemoryStep {
            state: MemoryStepState::Skipped,
            detail: Some("not asked for".to_string()),
            ms: None
        })
    );
    assert_eq!(
        result.steps.combine,
        Some(MemoryStep {
            state: MemoryStepState::Failed,
            detail: Some("not supported".to_string()),
            ms: Some(3)
        })
    );
    assert_eq!(
        result.steps.working_sets,
        MemoryStep {
            state: MemoryStepState::Done,
            detail: None,
            ms: Some(412)
        }
    );
    assert_eq!(
        result.steps.modified_list,
        Some(MemoryStep {
            state: MemoryStepState::Done,
            detail: None,
            ms: Some(1830)
        })
    );
    assert_eq!(
        result.steps.low_priority_standby,
        Some(MemoryStep {
            state: MemoryStepState::Done,
            detail: None,
            ms: None
        })
    );
    assert_eq!(result.total_ms.map(|ms| ms as i64), Some(2250));
    let requests = helper.requests();
    assert_eq!(
        requests[0],
        json!({
            "op": "memTrim",
            "pids": [1234, 5678],
            "shell": true,
            "purgeBelowMb": 2048,
            "createdBefore": 1_700_000_000_000_i64
        })
    );
    assert_eq!(
        requests.iter().filter(|r| r["op"] == "memResult").count(),
        3
    );
    // A bad list is never sent.
    let sent = requests.len();
    let bad_list = MemoryTrimOptions {
        shell: false,
        purge_below_mb: 0.0,
        created_before: 1,
    };
    assert!(message(c.memory_trim(&[1234, 4], &bad_list, None).await).contains("Not a process id"));
    // Nor is a request without the time the process list was read.
    let no_time = MemoryTrimOptions {
        shell: false,
        purge_below_mb: 0.0,
        created_before: 0,
    };
    assert!(message(c.memory_trim(&[1234], &no_time, None).await).contains("Not a time"));
    assert_eq!(helper.requests().len(), sent);
    c.close();
}

#[tokio::test]
async fn fails_a_memory_cleanup_the_helper_refuses_loses_or_does_not_end_in_time() {
    let path = pipe_path();
    // 'refused' | 'busy' | 'lost' | 'stuck' | 'silent' | 'broken'
    let mode = Arc::new(Mutex::new("refused"));
    let _helper = {
        let mode = mode.clone();
        fake_helper(&path, move |req| {
            let mode = *mode.lock();
            Reply::Json(if req["op"] == "memTrim" {
                match mode {
                    "refused" => json!({ "ok": false, "error": "Not a time." }),
                    "busy" => json!({ "ok": false, "error": HELPER_MEMORY_BUSY }),
                    _ => json!({ "ok": true, "id": 5 }),
                }
            } else {
                match mode {
                    "broken" => json!({ "ok": false, "error": "Unknown request." }),
                    "lost" => json!({ "ok": true, "id": 1, "running": false }),
                    "silent" => json!({ "ok": true, "id": 5, "running": false }),
                    _ => json!({ "ok": true, "id": 5, "running": true }),
                }
            })
        })
        .await
    };
    let c = client(HelperClientDeps {
        memory_poll_ms: Some(5),
        ..deps(&path)
    });
    let opts = MemoryTrimOptions {
        shell: false,
        purge_below_mb: 0.0,
        created_before: 1_700_000_000_000,
    };
    async fn failure(
        c: &Arc<dyn HelperClient>,
        opts: &MemoryTrimOptions,
        timeout_ms: Option<u64>,
    ) -> anyhow::Error {
        match c.memory_trim(&[1234], opts, timeout_ms).await {
            Ok(_) => anyhow::anyhow!("it did not fail"),
            Err(err) => err,
        }
    }
    // Refused before it started: an ordinary error (PlayOut may then trim by itself).
    let refused = failure(&c, &opts, None).await;
    assert_eq!(refused.to_string(), "Not a time.");
    assert!(refused.downcast_ref::<HelperMemoryBusyError>().is_none());
    // Everything else means a cleanup is, or may still be, running in the helper: nobody else may trim meanwhile.
    for (next, text) in [
        ("busy", "already running"),
        ("lost", "lost the memory cleanup"),
        ("silent", "did not report"),
        (
            "broken",
            "did not report the memory cleanup: Unknown request",
        ),
    ] {
        *mode.lock() = next;
        let err = failure(&c, &opts, None).await;
        assert!(err.to_string().contains(text), "{next}: {err}");
        assert!(
            err.downcast_ref::<HelperMemoryBusyError>().is_some(),
            "{next}"
        );
    }
    *mode.lock() = "stuck";
    let late = failure(&c, &opts, Some(30)).await;
    assert!(late.to_string().contains("did not finish in time"));
    assert!(late.downcast_ref::<HelperMemoryBusyError>().is_some());
    c.close();
}

#[tokio::test]
async fn throws_the_helper_error() {
    let path = pipe_path();
    let _helper = fake_helper(&path, |_| {
        Reply::Json(json!({ "ok": false, "error": "MSR 0x610 is locked" }))
    })
    .await;
    let c = client(deps(&path));
    assert!(message(c.set(Some(10.0), None).await).contains("locked"));
    assert!(message(c.restore().await).contains("locked"));
    c.close();
}

#[tokio::test]
async fn never_starts_the_helper_itself_a_missing_pipe_is_reported_as_not_running() {
    let c = client(HelperClientDeps {
        connect_wait_ms: Some(100),
        retry_ms: Some(20),
        ..deps(&pipe_path())
    });
    assert_eq!(message(c.info().await), not_running_message());
    assert_eq!(
        not_running_message(),
        "The power helper is not running: reinstall it in Settings › System."
    );
    // The client has no way to run anything (no schtasks /run): its deps take no command runner.
    assert!(!include_str!("helper_client.rs").contains("schtasks"));
    c.close();
}

#[tokio::test]
async fn connects_once_the_helper_opens_its_pipe_within_the_wait_after_boot_or_an_install() {
    let path = pipe_path();
    let c = client(HelperClientDeps {
        retry_ms: Some(10),
        ..deps(&path)
    });
    let late_helper = {
        let path = path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            fake_helper(&path, |_| {
                Reply::Json(json!({ "ok": true, "method": null, "cpu": "x", "version": 1 }))
            })
            .await
        })
    };
    c.wait_until_running(2_000).await.unwrap();
    assert!(c.info().await.unwrap().method.is_none());
    let late = client(HelperClientDeps {
        retry_ms: Some(10),
        ..deps(&pipe_path())
    });
    assert_eq!(
        message(late.wait_until_running(50).await),
        not_running_message()
    );
    c.close();
    late.close();
    drop(late_helper.await);
}

#[tokio::test]
async fn times_out_a_silent_helper_and_reconnects_for_the_next_request() {
    let path = pipe_path();
    let silent = Arc::new(Mutex::new(true));
    let helper = {
        let silent = silent.clone();
        fake_helper(&path, move |_| {
            if *silent.lock() {
                Reply::Silent
            } else {
                Reply::Json(json!({ "ok": true, "method": null, "cpu": "x", "version": 1 }))
            }
        })
        .await
    };
    let c = client(HelperClientDeps {
        request_timeout_ms: Some(100),
        ..deps(&path)
    });
    assert!(message(c.info().await).contains("did not answer"));
    *silent.lock() = false;
    assert_eq!(c.info().await.unwrap().cpu, "x");
    assert_eq!(helper.requests().len(), 2);
    c.close();
}

#[tokio::test]
async fn fails_the_request_when_the_helper_hangs_up_then_reconnects() {
    let path = pipe_path();
    let hang_up = Arc::new(Mutex::new(true));
    let _helper = {
        let hang_up = hang_up.clone();
        fake_helper(&path, move |_| {
            let mut hang_up = hang_up.lock();
            if *hang_up {
                *hang_up = false;
                return Reply::Close;
            }
            Reply::Json(json!({ "ok": true }))
        })
        .await
    };
    let c = client(deps(&path));
    assert!(message(c.restore().await).contains("closed the connection"));
    c.restore().await.unwrap();
    c.close();
}

#[tokio::test]
async fn refuses_requests_once_closed() {
    let c = client(deps(&pipe_path()));
    c.close();
    assert!(message(c.info().await).contains("closed"));
}

/// Not in the TS tests: a promise cannot be dropped, a Rust future can.
#[tokio::test]
async fn a_request_its_caller_stopped_waiting_for_still_runs_and_does_not_shift_the_answers() {
    let path = pipe_path();
    let helper = fake_helper(&path, |req| {
        Reply::Json(match req["op"].as_str() {
            Some("set") => json!({ "ok": true, "watts": req["watts"] }),
            _ => json!({ "ok": true }),
        })
    })
    .await;
    let c = client(deps(&path));
    c.wait_until_running(2_000).await.unwrap();
    // Polled once (the request is made), then dropped.
    assert!(c.set(Some(11.0), None).now_or_never().is_none());
    let queued = c.set(Some(12.0), None).now_or_never();
    assert!(queued.is_none());
    assert_eq!(
        c.set(Some(13.0), None).await.unwrap().watts,
        Some(13.0),
        "the answer of its own request"
    );
    let sent: Vec<Value> = helper
        .requests()
        .iter()
        .map(|r| r["watts"].clone())
        .collect();
    assert_eq!(sent, vec![json!(11), json!(12), json!(13)]);
    c.close();
}
