use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use parking_lot::Mutex;
use playout_shared::overlay::PadInfo;

use super::pad_reader::{
    create_pad_reader, parse_pad_line, restart_delay, stderr_message, PadEventSink, PadLine,
    PadProcess, PadProcessEvent, PadReader, PadReaderDeps, PadSpawn, PadSpawnOptions, ReaderState,
    ReaderStatus, CRASH_LIMIT,
};
use crate::logger::Logger;

/// The fake child process: what the reader wrote and did to it, and a way to make it speak.
struct FakeProc {
    sink: PadEventSink,
    written: Mutex<String>,
    stdin_ended: AtomicBool,
    killed: AtomicBool,
}

impl PadProcess for FakeProc {
    fn write_stdin(&self, chunk: &str) {
        self.written.lock().push_str(chunk);
    }

    fn end_stdin(&self) -> Result<()> {
        self.stdin_ended.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn kill(&self) -> Result<()> {
        self.killed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl FakeProc {
    fn out(&self, text: &str) {
        (self.sink)(PadProcessEvent::Stdout(text.to_string()));
    }

    fn err(&self, text: &str) {
        (self.sink)(PadProcessEvent::Stderr(text.to_string()));
    }

    fn exit(&self, code: i32) {
        (self.sink)(PadProcessEvent::Exit {
            code: Some(code),
            signal: None,
        });
    }

    fn error(&self, message: &str) {
        (self.sink)(PadProcessEvent::Error(message.to_string()));
    }

    fn killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
}

struct FakeSpawn {
    spawn: PadSpawn,
    procs: Arc<Mutex<Vec<Arc<FakeProc>>>>,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl FakeSpawn {
    fn count(&self) -> usize {
        self.procs.lock().len()
    }

    fn proc(&self, index: usize) -> Arc<FakeProc> {
        self.procs.lock()[index].clone()
    }

    fn last(&self) -> Arc<FakeProc> {
        self.procs.lock().last().cloned().expect("a process")
    }
}

fn fake_spawn() -> FakeSpawn {
    let procs: Arc<Mutex<Vec<Arc<FakeProc>>>> = Arc::default();
    let calls: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (procs_in, calls_in) = (procs.clone(), calls.clone());
    let spawn: PadSpawn = Arc::new(
        move |command: &str, args: &[String], _options: &PadSpawnOptions, sink: PadEventSink| {
            let mut call = vec![command.to_string()];
            call.extend(args.iter().cloned());
            calls_in.lock().push(call);
            let p = Arc::new(FakeProc {
                sink,
                written: Mutex::new(String::new()),
                stdin_ended: AtomicBool::new(false),
                killed: AtomicBool::new(false),
            });
            procs_in.lock().push(p.clone());
            let proc: Arc<dyn PadProcess> = p;
            Ok(proc)
        },
    );
    FakeSpawn {
        spawn,
        procs,
        calls,
    }
}

fn reader_with(
    fake: &FakeSpawn,
    sdl_dir: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
) -> PadReader {
    create_pad_reader(PadReaderDeps {
        log: Logger::silent(),
        sdl_dir: Arc::new(sdl_dir),
        close_game_bar: None,
        spawn: Some(fake.spawn.clone()),
    })
}

/// `vi.advanceTimersByTime(ms)`: the paused clock moves on, and the timers that came due get to run.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

fn pad(id: &str, name: &str, buttons: u32) -> PadInfo {
    PadInfo {
        id: id.to_string(),
        name: name.to_string(),
        buttons,
        axes: None,
        triggers: None,
    }
}

fn status(state: ReaderState, message: Option<&str>) -> ReaderStatus {
    ReaderStatus {
        state,
        message: message.map(str::to_string),
    }
}

// describe('parsePadLine')

#[test]
fn parses_the_ready_line() {
    assert_eq!(
        parse_pad_line("{\"ready\":true,\"sdl\":true,\"sdlError\":\"\"}"),
        Some(PadLine::Ready {
            sdl: true,
            sdl_error: String::new()
        })
    );
    assert_eq!(
        parse_pad_line("{\"ready\":true,\"sdl\":false,\"sdlError\":\"Unable to load DLL\"}\r"),
        Some(PadLine::Ready {
            sdl: false,
            sdl_error: "Unable to load DLL".to_string()
        })
    );
}

#[test]
fn parses_pads_masking_the_buttons_to_17_bits_and_dropping_malformed_entries() {
    assert_eq!(
        parse_pad_line(
            "{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"Controller 1 (XInput)\",\"buttons\":65537},{\"id\":\"sdl:3\",\"name\":\"\",\"buttons\":1.5},{\"name\":\"x\"},null,{\"id\":\"sdl:4\",\"name\":\"DualSense\",\"buttons\":262143}]}"
        ),
        Some(PadLine::Pads {
            pads: vec![
                pad("xinput:0", "Controller 1 (XInput)", 65537),
                pad("sdl:3", "Controller", 0),
                pad("sdl:4", "DualSense", 0x1ffff),
            ]
        })
    );
    assert_eq!(
        parse_pad_line("{\"pads\":[]}"),
        Some(PadLine::Pads { pads: vec![] })
    );
}

#[test]
fn keeps_sticks_and_triggers_clamped_and_leaves_out_malformed_ones() {
    assert_eq!(
        parse_pad_line(
            "{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P\",\"buttons\":0,\"axes\":[1,-0.609375,-0,-2],\"triggers\":[1,0.5]},{\"id\":\"sdl:1\",\"name\":\"S\",\"buttons\":1,\"axes\":[0,0,0],\"triggers\":[2,\"x\"]}]}"
        ),
        Some(PadLine::Pads {
            pads: vec![
                PadInfo {
                    axes: Some([1.0, -0.609375, 0.0, -1.0]),
                    triggers: Some([1.0, 0.5]),
                    ..pad("xinput:0", "P", 0)
                },
                pad("sdl:1", "S", 1),
            ]
        })
    );
    // The -0 really became 0 (the two compare equal, so the sign is looked at).
    let Some(PadLine::Pads { pads }) = parse_pad_line(
        "{\"pads\":[{\"id\":\"a\",\"name\":\"P\",\"buttons\":0,\"axes\":[-0.0,0,0,0]}]}",
    ) else {
        panic!("pads expected");
    };
    assert!(pads[0].axes.unwrap()[0].is_sign_positive());
}

#[test]
fn ignores_noise() {
    assert_eq!(parse_pad_line(""), None);
    assert_eq!(parse_pad_line("WARNING: something"), None);
    assert_eq!(parse_pad_line("{broken"), None);
    assert_eq!(parse_pad_line("{\"other\":1}"), None);
}

// describe('stderrMessage and restartDelay')

#[test]
fn keeps_the_first_non_empty_stderr_line_capped() {
    assert_eq!(
        stderr_message("\r\nAdd-Type : c:\\x.cs(3) : error CS1002\r\nAt line:1 char:1\r\n")
            .as_deref(),
        Some("Add-Type : c:\\x.cs(3) : error CS1002")
    );
    assert_eq!(stderr_message("   \n"), None);
    assert_eq!(stderr_message(&"x".repeat(500)).unwrap().len(), 300);
}

#[test]
fn doubles_from_1_s_up_to_30_s() {
    assert_eq!(
        [1, 2, 3, 4, 5, 6, 10].map(restart_delay),
        [1000, 2000, 4000, 8000, 16000, 30000, 30000]
    );
}

// describe('createPadReader')

#[tokio::test(start_paused = true)]
async fn spawns_powershell_with_the_script_on_stdin_crlf_and_reports_ready_and_pads() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || Some(PathBuf::from("C:\\Emu's\\Ryujinx")));
    let statuses: Arc<Mutex<Vec<ReaderState>>> = Arc::default();
    let pads_seen: Arc<Mutex<Vec<Vec<u32>>>> = Arc::default();
    let statuses_in = statuses.clone();
    let _off_status = reader.on_status(move |s| statuses_in.lock().push(s.state));
    let pads_in = pads_seen.clone();
    let _off_pads = reader.on_pads(move |pads| {
        pads_in
            .lock()
            .push(pads.iter().map(|p| p.buttons).collect())
    });
    reader.start();
    assert_eq!(
        fake.calls.lock()[0],
        vec![
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "-"
        ]
    );
    let p = fake.proc(0);
    let b64 = STANDARD.encode("C:\\Emu's\\Ryujinx".as_bytes());
    let written = p.written.lock().clone();
    assert!(written.contains(&format!("FromBase64String('{b64}')), 16, $false)")));
    // The here-string must be followed by a blank line, or powershell.exe swallows the Run line into it.
    assert!(written.contains("\r\n'@\r\n\r\n[PlayOutPadReader]::Run("));
    // /[^\r]\n/ must not match: every line feed follows a carriage return.
    let bytes = written.as_bytes();
    assert!(!written.is_empty() && bytes[0] != b'\n');
    assert!((1..bytes.len()).all(|i| bytes[i] != b'\n' || bytes[i - 1] == b'\r'));
    assert!(!p.stdin_ended.load(Ordering::SeqCst));
    assert_eq!(reader.status().state, ReaderState::Starting);

    p.out("{\"ready\":true,\"sdl\":true,\"sdlError\":\"\"}\r\n{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P1\",\"bu");
    assert_eq!(reader.status(), status(ReaderState::Running, None));
    assert_eq!(reader.pads(), Vec::<PadInfo>::new());
    p.out("ttons\":1}]}\r\n");
    assert_eq!(reader.pads(), vec![pad("xinput:0", "P1", 1)]);
    // The same state again is not a change.
    p.out("{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P1\",\"buttons\":1}]}\r\n");
    p.out("{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P1\",\"buttons\":0}]}\r\n");
    assert_eq!(*pads_seen.lock(), vec![vec![1], vec![0]]);
    assert_eq!(
        *statuses.lock(),
        vec![ReaderState::Starting, ReaderState::Running]
    );
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn restarts_with_backoff_after_an_exit_clearing_pads_and_asks_sdl_dir_again() {
    let fake = fake_spawn();
    let asked = Arc::new(AtomicUsize::new(0));
    let asked_in = asked.clone();
    let reader = reader_with(&fake, move || {
        asked_in.fetch_add(1, Ordering::SeqCst);
        None
    });
    reader.start();
    fake.proc(0).out(
        "{\"ready\":true,\"sdl\":false,\"sdlError\":\"\"}\n{\"pads\":[{\"id\":\"xinput:1\",\"name\":\"P\",\"buttons\":0}]}\n",
    );
    assert_eq!(reader.pads().len(), 1);
    fake.proc(0).err("Something broke\r\nAt line:1\r\n");
    fake.proc(0).exit(1);
    assert_eq!(reader.pads(), Vec::<PadInfo>::new());
    assert_eq!(
        reader.status(),
        status(ReaderState::Starting, Some("Something broke"))
    );
    advance(999).await;
    assert_eq!(fake.count(), 1);
    advance(1).await;
    assert_eq!(fake.count(), 2);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    fake.proc(1).exit(1);
    advance(1999).await;
    assert_eq!(fake.count(), 2);
    advance(1).await;
    assert_eq!(fake.count(), 3);
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn gives_up_after_crash_limit_fast_exits_with_the_stderr_message_and_start_tries_again() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    reader.start();
    for i in 0..CRASH_LIMIT {
        let p = fake.last();
        p.err("Add-Type : Cannot add type. Compilation errors occurred.\r\n");
        p.exit(1);
        advance(restart_delay(i + 1)).await;
    }
    assert_eq!(fake.count(), CRASH_LIMIT);
    assert_eq!(
        reader.status(),
        status(
            ReaderState::Unavailable,
            Some("Add-Type : Cannot add type. Compilation errors occurred.")
        )
    );
    reader.start();
    assert_eq!(fake.count(), CRASH_LIMIT + 1);
    assert_eq!(reader.status().state, ReaderState::Starting);
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn does_not_give_up_on_exits_spread_over_more_than_a_minute() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    reader.start();
    for _ in 0..CRASH_LIMIT * 2 {
        fake.last().exit(1);
        advance(30_000).await;
    }
    assert_eq!(reader.status().state, ReaderState::Starting);
    assert!(fake.count() > CRASH_LIMIT);
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn treats_a_spawn_error_like_an_exit() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    reader.start();
    fake.proc(0).error("spawn powershell.exe ENOENT");
    assert_eq!(
        reader.status(),
        status(ReaderState::Starting, Some("spawn powershell.exe ENOENT"))
    );
    // A later exit event of the same process is not counted twice.
    fake.proc(0).exit(1);
    advance(1000).await;
    assert_eq!(fake.count(), 2);
    reader.stop();
}

// PORT-NOTE: not in the TypeScript suite, where `spawn` throwing was the same path as the test above (Node reports
// a missing program through the 'error' event). The Rust spawn seam returns an error instead, so that path is
// tested here.
#[tokio::test(start_paused = true)]
async fn counts_a_spawn_that_fails_outright_like_an_exit() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_in = attempts.clone();
    let spawn: PadSpawn = Arc::new(
        move |_command: &str,
              _args: &[String],
              _options: &PadSpawnOptions,
              _sink: PadEventSink|
              -> Result<Arc<dyn PadProcess>> {
            attempts_in.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("spawn powershell.exe ENOENT"))
        },
    );
    let reader = create_pad_reader(PadReaderDeps {
        log: Logger::silent(),
        sdl_dir: Arc::new(|| None::<PathBuf>),
        close_game_bar: Some(Arc::new(|| true)),
        spawn: Some(spawn),
    });
    reader.start();
    assert_eq!(
        reader.status(),
        status(ReaderState::Starting, Some("spawn powershell.exe ENOENT"))
    );
    advance(1000).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    reader.stop();
    advance(60_000).await;
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn restarts_a_reader_that_never_says_ready() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    reader.start();
    advance(30_000).await;
    assert!(fake.proc(0).killed());
    advance(1000).await;
    assert_eq!(fake.count(), 2);
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn stop_closes_stdin_kills_a_lingering_process_clears_pads_and_does_not_restart() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    reader.start();
    reader.start(); // no second process
    assert_eq!(fake.count(), 1);
    fake.proc(0).out(
        "{\"ready\":true,\"sdl\":false,\"sdlError\":\"\"}\n{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P\",\"buttons\":0}]}\n",
    );
    let seen: Arc<Mutex<Vec<Vec<PadInfo>>>> = Arc::default();
    let seen_in = seen.clone();
    let _off = reader.on_pads(move |pads| seen_in.lock().push(pads.to_vec()));
    reader.stop();
    assert!(fake.proc(0).stdin_ended.load(Ordering::SeqCst));
    assert!(seen.lock().contains(&vec![]));
    assert_eq!(reader.status().state, ReaderState::Unavailable);
    fake.proc(0).exit(0);
    advance(60_000).await;
    assert_eq!(fake.count(), 1);
    assert!(fake.proc(0).killed());
}

#[tokio::test(start_paused = true)]
async fn unsubscribes_listeners() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_in = seen.clone();
    let off = reader.on_pads(move |_| {
        seen_in.fetch_add(1, Ordering::SeqCst);
    });
    off();
    reader.start();
    fake.proc(0)
        .out("{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P\",\"buttons\":3}]}\n");
    assert_eq!(seen.load(Ordering::SeqCst), 0);
    reader.stop();
}

// PORT-NOTE: the next three are not in the TypeScript suite. stop() can come from a listener or from another thread
// while the reader is busy; nothing of the stopped run may survive it.
#[tokio::test(start_paused = true)]
async fn a_stop_from_a_status_listener_starts_no_process() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    let to_stop = reader.clone();
    let off = reader.on_status(move |s| {
        if s.state == ReaderState::Starting {
            to_stop.stop();
        }
    });
    reader.start();
    advance(60_000).await;
    assert_eq!(fake.count(), 0);
    assert_eq!(reader.status().state, ReaderState::Unavailable);
    off();
    // It can still be started again.
    reader.start();
    assert_eq!(fake.count(), 1);
    assert_eq!(reader.status().state, ReaderState::Starting);
    reader.stop();
}

#[tokio::test(start_paused = true)]
async fn a_stop_while_the_process_is_being_started_ends_that_process() {
    let fake = fake_spawn();
    let slot: Arc<Mutex<Option<PadReader>>> = Arc::default();
    let (slot_in, spawn_in) = (slot.clone(), fake.spawn.clone());
    let spawn: PadSpawn = Arc::new(
        move |command: &str,
              args: &[String],
              options: &PadSpawnOptions,
              sink: PadEventSink|
              -> Result<Arc<dyn PadProcess>> {
            let proc = spawn_in(command, args, options, sink)?;
            // As another thread would, before the reader has been handed the process.
            let to_stop = slot_in.lock().take();
            if let Some(reader) = to_stop {
                reader.stop();
            }
            Ok(proc)
        },
    );
    let reader = create_pad_reader(PadReaderDeps {
        log: Logger::silent(),
        sdl_dir: Arc::new(|| None::<PathBuf>),
        close_game_bar: None,
        spawn: Some(spawn),
    });
    *slot.lock() = Some(reader.clone());
    reader.start();
    let p = fake.proc(0);
    assert!(p.stdin_ended.load(Ordering::SeqCst));
    assert!(p.killed());
    assert_eq!(*p.written.lock(), "");
    p.exit(1);
    advance(60_000).await;
    assert_eq!(fake.count(), 1);
    assert_eq!(reader.status().state, ReaderState::Unavailable);
}

#[tokio::test(start_paused = true)]
async fn lines_left_after_a_stop_do_not_bring_the_pads_back() {
    let fake = fake_spawn();
    let reader = reader_with(&fake, || None);
    let to_stop = reader.clone();
    let off = reader.on_pads(move |pads| {
        if !pads.is_empty() {
            to_stop.stop();
        }
    });
    reader.start();
    fake.proc(0).out(
        "{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P\",\"buttons\":1}]}\n{\"pads\":[{\"id\":\"xinput:0\",\"name\":\"P\",\"buttons\":2}]}\n{\"ready\":true,\"sdl\":false,\"sdlError\":\"\"}\n",
    );
    assert_eq!(reader.pads(), Vec::<PadInfo>::new());
    assert_eq!(reader.status().state, ReaderState::Unavailable);
    off();
}

// describe.skipIf(process.platform !== 'win32')('pad reader on Windows')

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn compiles_the_c_sharp_and_reports_ready_from_a_real_powershell_exe_then_stops() {
    let reader = create_pad_reader(PadReaderDeps {
        log: Logger::silent(),
        sdl_dir: Arc::new(|| None::<PathBuf>),
        close_game_bar: None,
        spawn: None,
    });
    let ready = Arc::new(tokio::sync::Notify::new());
    let ready_in = ready.clone();
    let _off = reader.on_status(move |s| {
        if s.state == ReaderState::Running {
            ready_in.notify_one();
        }
    });
    reader.start();
    let waited = tokio::time::timeout(Duration::from_secs(30), ready.notified()).await;
    let status_then = reader.status();
    let _pads: Vec<PadInfo> = reader.pads();
    reader.stop();
    waited.expect("the reader said ready within 30 s");
    assert_eq!(status_then, status(ReaderState::Running, None));
}
