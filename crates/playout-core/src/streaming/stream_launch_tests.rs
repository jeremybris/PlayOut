use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::FutureExt;
use futures::poll;
use parking_lot::Mutex;
use playout_shared::types::{PlayOutEvent, SessionEndedPayload, SessionStartedPayload};
use regex::Regex;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::stream_launch::*;
use crate::events::EventBus;
use crate::host::host;
use crate::launcher::launcher::{SpawnOptions, SpawnStdio};
use crate::launcher::types::ChildProcess;
use crate::logger::Logger;

fn token() -> String {
    "a".repeat(64)
}

fn test_pipe() -> String {
    let id = hex::encode(rand::random::<[u8; 6]>());
    if cfg!(windows) {
        format!("\\\\.\\pipe\\playout-test-{id}")
    } else {
        std::env::temp_dir()
            .join(format!("playout-test-{id}.sock"))
            .to_string_lossy()
            .into_owned()
    }
}

fn temp_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("playout-stream-launch-")
        .tempdir()
        .unwrap()
}

/// A token file; its folder goes away with the first value.
fn token_file() -> (tempfile::TempDir, PathBuf) {
    let dir = temp_dir();
    let file = dir.path().join("stream-launch.token");
    std::fs::write(&file, token()).unwrap();
    (dir, file)
}

fn run_line() -> String {
    format!("{}\n", json!({ "op": "run", "token": token() }))
}

fn error_line(message: &str) -> Vec<String> {
    vec![json!({ "event": "error", "message": message }).to_string()]
}

type Waiting = Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>;

struct Harness {
    pipe_name: String,
    token_file: PathBuf,
    gone: Arc<Mutex<Vec<String>>>,
    waiting: Waiting,
    server: Arc<dyn StreamLaunchServer>,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn end_game(&self, game_id: &str) {
        if let Some(resolve) = self.waiting.lock().remove(game_id) {
            let _ = resolve.send(());
        }
    }

    fn client_options(&self) -> StreamLaunchClientOptions {
        StreamLaunchClientOptions {
            pipe_name: self.pipe_name.clone(),
            token_file: self.token_file.clone(),
            ..Default::default()
        }
    }

    fn start_client(&self) -> tokio::task::JoinHandle<i32> {
        let options = self.client_options();
        tokio::spawn(async move { run_stream_launch_client(&["--stream-launch"], options).await })
    }

    fn active(&self) -> Option<String> {
        self.server.active()
    }
}

fn started(game_id: &str) -> StreamLaunchRunResult {
    StreamLaunchRunResult::Started {
        game_id: game_id.to_string(),
    }
}

fn runs(game_id: &'static str) -> OnRunFn {
    Arc::new(move || async move { started(game_id) }.boxed())
}

async fn start_server_with(change: impl FnOnce(&mut StreamLaunchServerDeps)) -> Harness {
    let pipe_name = test_pipe();
    let gone: Arc<Mutex<Vec<String>>> = Arc::default();
    let waiting: Waiting = Arc::default();
    let mut deps = StreamLaunchServerDeps {
        pipe_name: pipe_name.clone(),
        token: token(),
        on_run: runs("steam:620"),
        wait_ended: {
            let waiting = waiting.clone();
            Arc::new(move |game_id, _signal| {
                let (resolve, ended) = oneshot::channel();
                waiting.lock().insert(game_id.to_string(), resolve);
                async move {
                    let _ = ended.await;
                    Ok(())
                }
                .boxed()
            })
        },
        on_client_gone: {
            let gone = gone.clone();
            Arc::new(move |game_id| {
                gone.lock().push(game_id.to_string());
                async { Ok(()) }.boxed()
            })
        },
        log: Logger::silent(),
        request_timeout_ms: None,
    };
    change(&mut deps);
    let server = create_stream_launch_server(deps);
    server.listen().await.unwrap();
    let (dir, token_file) = token_file();
    Harness {
        pipe_name,
        token_file,
        gone,
        waiting,
        server,
        _dir: dir,
    }
}

async fn start_server() -> Harness {
    start_server_with(|_| {}).await
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn wait_until(check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_millis(3000);
    while !check() {
        assert!(
            Instant::now() <= deadline,
            "timed out waiting for condition"
        );
        sleep(10).await;
    }
}

/// A raw client: send one line, collect every line until the pipe closes.
async fn raw_client(pipe_name: &str, line: &str) -> Vec<String> {
    let mut socket = open_pipe(pipe_name).await.unwrap();
    socket.write_all(line.as_bytes()).await.unwrap();
    let mut data = String::new();
    socket.read_to_string(&mut data).await.unwrap();
    data.split('\n')
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

fn collect_lines() -> (Arc<Mutex<Vec<String>>>, ClientLogFn) {
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let log: ClientLogFn = {
        let lines = lines.clone();
        Arc::new(move |line| lines.lock().push(line.to_string()))
    };
    (lines, log)
}

// --- stream launch helpers ---

#[test]
fn recognises_the_flag_in_argv() {
    assert!(has_stream_launch_flag(&["PlayOut.exe", "--stream-launch"]));
    assert!(has_stream_launch_flag(&[
        "PlayOut.exe",
        "--stream-launch=steam:620"
    ]));
    assert!(!has_stream_launch_flag(&[
        "PlayOut.exe",
        "--stream-launcher"
    ]));
    assert!(!has_stream_launch_flag(&["PlayOut.exe"]));
}

#[test]
fn derives_a_stable_per_user_pipe_name_without_the_user_name_in_it() {
    let a = stream_launch_pipe_name(Some("PC\\Jeremy"));
    assert!(Regex::new(r"^\\\\\.\\pipe\\playout-stream-[0-9a-f]{16}$")
        .unwrap()
        .is_match(&a));
    assert!(!a.contains("Jeremy"));
    assert_eq!(stream_launch_pipe_name(Some("pc\\jeremy")), a);
    assert_ne!(stream_launch_pipe_name(Some("PC\\Other")), a);
    assert!(stream_launch_pipe_name(None).contains("playout-stream-"));
}

#[tokio::test]
async fn creates_the_token_once_and_reuses_it() {
    let dir = temp_dir();
    let file = dir.path().join("streaming").join("stream-launch.token");
    let first = ensure_stream_launch_token(&file).await.unwrap();
    assert!(Regex::new("^[0-9a-f]{64}$").unwrap().is_match(&first));
    assert_eq!(ensure_stream_launch_token(&file).await.unwrap(), first);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), first);
    std::fs::write(&file, "garbage").unwrap();
    assert_ne!(ensure_stream_launch_token(&file).await.unwrap(), first);
}

// --- stream launch server and client ---

#[tokio::test]
async fn runs_the_game_blocks_until_it_ends_then_exits_0() {
    let h = start_server().await;
    let (lines, log) = collect_lines();
    let options = StreamLaunchClientOptions {
        log: Some(log),
        ..h.client_options()
    };
    let exit =
        tokio::spawn(
            async move { run_stream_launch_client(&["x", "--stream-launch"], options).await },
        );
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    sleep(50).await;
    assert!(!exit.is_finished());
    h.end_game("steam:620");
    assert_eq!(exit.await.unwrap(), 0);
    assert!(lines.lock().contains(&"started steam:620".to_string()));
    assert!(h.gone.lock().is_empty());
    wait_until(|| h.active().is_none()).await;
}

#[tokio::test]
async fn reports_a_failed_launch_as_exit_code_1() {
    let h = start_server_with(|deps| {
        deps.on_run = Arc::new(|| {
            async {
                StreamLaunchRunResult::Error {
                    error: "nothing armed".to_string(),
                }
            }
            .boxed()
        })
    })
    .await;
    let (lines, log) = collect_lines();
    let options = StreamLaunchClientOptions {
        log: Some(log),
        ..h.client_options()
    };
    let code = run_stream_launch_client(&["--stream-launch"], options).await;
    assert_eq!(code, 1);
    assert!(lines
        .lock()
        .contains(&"PlayOut refused: nothing armed".to_string()));
}

#[tokio::test]
async fn closes_the_game_when_the_client_goes_away_the_viewer_quit_the_stream() {
    let h = start_server().await;
    let mut socket = open_pipe(&h.pipe_name).await.unwrap();
    socket.write_all(run_line().as_bytes()).await.unwrap();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    drop(socket);
    wait_until(|| !h.gone.lock().is_empty()).await;
    assert_eq!(*h.gone.lock(), ["steam:620"]);
    assert_eq!(h.active(), None);
}

#[tokio::test]
async fn closes_a_game_whose_client_left_while_it_was_starting() {
    let (release, released) = oneshot::channel::<()>();
    let released = released.shared();
    let h = start_server_with(|deps| {
        deps.on_run = Arc::new(move || {
            let released = released.clone();
            async move {
                let _ = released.await;
                started("rom:snes:smw")
            }
            .boxed()
        })
    })
    .await;
    let mut socket = open_pipe(&h.pipe_name).await.unwrap();
    socket.write_all(run_line().as_bytes()).await.unwrap();
    sleep(50).await;
    drop(socket);
    sleep(50).await;
    release.send(()).unwrap();
    wait_until(|| !h.gone.lock().is_empty()).await;
    assert_eq!(*h.gone.lock(), ["rom:snes:smw"]);
}

#[tokio::test]
async fn keeps_the_stream_slot_until_the_game_of_a_client_that_left_is_closed() {
    type Release = Arc<Mutex<Option<oneshot::Sender<()>>>>;
    fn release(slot: &Release) {
        slot.lock().take().unwrap().send(()).unwrap();
    }
    let release_run: Release = Arc::default();
    let release_stop: Release = Arc::default();
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let run_calls = Arc::new(AtomicUsize::new(0));
    let h = start_server_with(|deps| {
        deps.on_run = {
            let (release_run, order, run_calls) =
                (release_run.clone(), order.clone(), run_calls.clone());
            Arc::new(move || {
                run_calls.fetch_add(1, Ordering::SeqCst);
                order.lock().push("run".to_string());
                let (resolve, released) = oneshot::channel();
                *release_run.lock() = Some(resolve);
                async move {
                    let _ = released.await;
                    started("steam:620")
                }
                .boxed()
            })
        };
        deps.on_client_gone = {
            let (release_stop, order) = (release_stop.clone(), order.clone());
            Arc::new(move |game_id| {
                order.lock().push(format!("gone {game_id}"));
                let (resolve, released) = oneshot::channel();
                *release_stop.lock() = Some(resolve);
                let order = order.clone();
                async move {
                    let _ = released.await;
                    order.lock().push("stopped".to_string());
                    Ok(())
                }
                .boxed()
            })
        };
    })
    .await;
    let has = |entry: &str| order.lock().iter().any(|o| o == entry);
    let mut a = open_pipe(&h.pipe_name).await.unwrap();
    a.write_all(run_line().as_bytes()).await.unwrap();
    wait_until(|| run_calls.load(Ordering::SeqCst) == 1).await;
    drop(a);
    sleep(50).await;

    // Client B reconnects while A's launch is still pending, then again while A's game is being closed.
    let line = run_line();
    assert_eq!(raw_client(&h.pipe_name, &line).await, error_line("busy"));
    release(&release_run);
    wait_until(|| has("gone steam:620")).await;
    assert_eq!(raw_client(&h.pipe_name, &line).await, error_line("busy"));
    assert_eq!(run_calls.load(Ordering::SeqCst), 1);

    release(&release_stop);
    wait_until(|| h.active().is_none() && has("stopped")).await;
    let b = h.start_client();
    wait_until(|| run_calls.load(Ordering::SeqCst) == 2).await;
    release(&release_run);
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    h.end_game("steam:620");
    assert_eq!(b.await.unwrap(), 0);
    assert_eq!(*order.lock(), ["run", "gone steam:620", "stopped", "run"]);
}

#[tokio::test]
async fn refuses_a_wrong_token_junk_and_a_second_stream() {
    let run_calls = Arc::new(AtomicUsize::new(0));
    let h = start_server_with(|deps| {
        let run_calls = run_calls.clone();
        deps.on_run = Arc::new(move || {
            run_calls.fetch_add(1, Ordering::SeqCst);
            async { started("steam:620") }.boxed()
        })
    })
    .await;
    let wrong = format!("{}\n", json!({ "op": "run", "token": "b" }));
    assert_eq!(
        raw_client(&h.pipe_name, &wrong).await,
        error_line("unauthorized")
    );
    assert_eq!(
        raw_client(&h.pipe_name, "hello\n").await,
        error_line("unknown request")
    );
    assert_eq!(run_calls.load(Ordering::SeqCst), 0);

    let first = h.start_client();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    assert_eq!(
        raw_client(&h.pipe_name, &run_line()).await,
        error_line("busy")
    );
    h.end_game("steam:620");
    assert_eq!(first.await.unwrap(), 0);
    assert_eq!(run_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn drops_a_client_on_request_its_game_closes_and_the_slot_is_free_again() {
    let h = start_server().await;
    let exit = h.start_client();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    h.server.drop_client();
    assert_eq!(exit.await.unwrap(), 1);
    wait_until(|| !h.gone.lock().is_empty()).await;
    assert_eq!(*h.gone.lock(), ["steam:620"]);
    wait_until(|| h.active().is_none()).await;
    // Nothing connected: nothing to drop.
    h.server.drop_client();
    assert_eq!(*h.gone.lock(), ["steam:620"]);
}

#[tokio::test]
async fn does_not_close_games_when_playout_itself_shuts_the_server_down() {
    let h = start_server().await;
    let exit = h.start_client();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    h.server.close().await;
    assert_eq!(exit.await.unwrap(), 1);
    assert!(h.gone.lock().is_empty());
}

#[tokio::test]
async fn starts_playout_once_when_the_pipe_is_missing_and_retries_until_it_answers() {
    let pipe_name = test_pipe();
    let (_dir, file) = token_file();
    let starts = Arc::new(AtomicUsize::new(0));
    let start_app: Arc<dyn Fn() + Send + Sync> = {
        let (pipe_name, starts) = (pipe_name.clone(), starts.clone());
        Arc::new(move || {
            starts.fetch_add(1, Ordering::SeqCst);
            let pipe_name = pipe_name.clone();
            // PlayOut comes up a little later, like a real start.
            tokio::spawn(async move {
                sleep(100).await;
                let server = create_stream_launch_server(StreamLaunchServerDeps {
                    pipe_name,
                    token: token(),
                    on_run: runs("steam:620"),
                    wait_ended: Arc::new(|_, _| async { Ok(()) }.boxed()),
                    on_client_gone: Arc::new(|_| async { Ok(()) }.boxed()),
                    log: Logger::silent(),
                    request_timeout_ms: None,
                });
                server.listen().await.unwrap();
            });
        })
    };
    let code = run_stream_launch_client(
        &["--stream-launch"],
        StreamLaunchClientOptions {
            pipe_name,
            token_file: file,
            retry_ms: Some(20),
            start_app: Some(start_app),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gives_up_after_the_connect_timeout() {
    let (_dir, file) = token_file();
    let starts = Arc::new(AtomicUsize::new(0));
    let counted = starts.clone();
    let code = run_stream_launch_client(
        &["--stream-launch"],
        StreamLaunchClientOptions {
            pipe_name: test_pipe(),
            token_file: file,
            connect_timeout_ms: Some(100),
            retry_ms: Some(20),
            start_app: Some(Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(code, 1);
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}

// The original also checked `child.unref()`: a Rust child never keeps its parent alive, so there is nothing to call.
#[test]
fn starts_playout_through_explorer_so_it_outlives_the_stream_job() {
    type Call = (String, Vec<String>, SpawnOptions);
    let calls: Arc<Mutex<Vec<Call>>> = Arc::default();
    let recorded = calls.clone();
    start_play_out(Some(&move |file, args, options| {
        recorded
            .lock()
            .push((file.to_string(), args.to_vec(), options.clone()));
        Ok(ChildProcess::new(None))
    }));
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    // By full path, never looked up in the current folder.
    let windows = env("SystemRoot")
        .or_else(|| env("windir"))
        .unwrap_or_else(|| "C:\\Windows".to_string());
    let explorer = Path::new(&windows).join("explorer.exe");
    let exe = env("PORTABLE_EXECUTABLE_FILE")
        .unwrap_or_else(|| host().exe_path().to_string_lossy().into_owned());
    assert_eq!(
        *calls.lock(),
        [(
            explorer.to_string_lossy().into_owned(),
            vec![exe],
            SpawnOptions {
                detached: true,
                stdio: SpawnStdio::Ignore,
                ..Default::default()
            }
        )]
    );
}

#[tokio::test]
async fn exits_2_without_the_flag() {
    let options = StreamLaunchClientOptions {
        pipe_name: test_pipe(),
        token_file: PathBuf::from("x"),
        ..Default::default()
    };
    assert_eq!(run_stream_launch_client::<&str>(&[], options).await, 2);
}

/// Not in the original: when the client leaves, the wait still runs to its end (the streaming service clears its
/// state there), as a promise nobody awaits does.
#[tokio::test]
async fn lets_the_wait_finish_after_the_client_left() {
    let finished = Arc::new(AtomicBool::new(false));
    let h = start_server_with(|deps| {
        let finished = finished.clone();
        deps.wait_ended = Arc::new(move |_, signal| {
            let finished = finished.clone();
            async move {
                signal.cancelled().await;
                sleep(20).await;
                finished.store(true, Ordering::SeqCst);
                Ok(())
            }
            .boxed()
        })
    })
    .await;
    let exit = h.start_client();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    h.server.close().await;
    assert_eq!(exit.await.unwrap(), 1);
    wait_until(|| finished.load(Ordering::SeqCst)).await;
}

/// Not in the original's tests: its `run(socket).catch(...)` answers the client when serving it blew up.
#[tokio::test]
async fn answers_the_client_and_frees_the_slot_when_the_launch_panics() {
    let run_calls = Arc::new(AtomicUsize::new(0));
    let h = start_server_with(|deps| {
        let run_calls = run_calls.clone();
        deps.on_run = Arc::new(move || {
            let call = run_calls.fetch_add(1, Ordering::SeqCst);
            async move {
                assert!(call > 0, "launcher broke");
                started("steam:620")
            }
            .boxed()
        })
    })
    .await;
    assert_eq!(
        raw_client(&h.pipe_name, &run_line()).await,
        error_line("launcher broke")
    );
    assert_eq!(h.active(), None);

    let next = h.start_client();
    wait_until(|| h.active().as_deref() == Some("steam:620")).await;
    h.end_game("steam:620");
    assert_eq!(next.await.unwrap(), 0);
}

// --- sessionEndWaiter ---

fn session_ended(game_id: &str, minutes: i64) -> PlayOutEvent {
    PlayOutEvent::SessionEnded(SessionEndedPayload {
        game_id: game_id.to_string(),
        started_at: "a".to_string(),
        ended_at: "b".to_string(),
        minutes,
    })
}

#[tokio::test]
async fn resolves_when_the_game_session_ends_or_another_game_replaces_it() {
    let events = EventBus::default();
    let running = Arc::new(Mutex::new(Some("steam:620".to_string())));
    let wait = session_end_waiter(SessionEndSources {
        events: events.clone(),
        running: {
            let running = running.clone();
            Arc::new(move || running.lock().clone())
        },
    });

    let mut done = wait("steam:620", CancellationToken::new());
    events.emit(session_ended("steam:1", 0));
    assert!(poll!(&mut done).is_pending());
    events.emit(session_ended("steam:620", 1));
    assert!(poll!(&mut done).is_ready());

    let mut replaced = wait("steam:620", CancellationToken::new());
    events.emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
        game_id: "steam:2".to_string(),
        started_at: "c".to_string(),
    }));
    assert!(poll!(&mut replaced).is_ready());

    *running.lock() = None;
    let ac = CancellationToken::new();
    let mut untracked = wait("steam:620", ac.clone());
    events.emit(session_ended("steam:620", 0));
    assert!(poll!(&mut untracked).is_pending());
    ac.cancel();
    assert!(poll!(&mut untracked).is_ready());
}
