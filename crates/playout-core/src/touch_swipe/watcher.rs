//! The touch watcher (docs/home-overlay.md, "Touch swipe"): one powershell.exe running script.rs while it is wanted (a
//! game runs and Settings › Controls › Swipe from the left opens the overlay is on). It calls on_swipe for each swipe
//! from the left half of a touchscreen (at most once a second, see gesture.rs). Closing its stdin ends it; a watcher
//! that keeps failing is given up on until the next start.

use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, Notify};

use super::gesture::{
    create_swipe_recognizer, parse_touch_line, SwipeRecognizer, TouchLine, TouchSource,
};
use super::script::touch_swipe_script;
use crate::logger::Logger;
use crate::native_host::pad_reader::{
    PadEventSink, PadProcess, PadProcessEvent, PadSpawn, PadSpawnOptions,
};
use crate::util::text::js_trim;

#[derive(Clone)]
pub struct TouchSwipeDeps {
    pub log: Logger,
    pub on_swipe: Arc<dyn Fn() + Send + Sync>,
    pub spawn: Option<PadSpawn>,
}

/// Given up on after this many failed starts (each one waits a little longer).
const MAX_RESTARTS: u32 = 3;
const STOP_GRACE_MS: u64 = 2_000;

// --- the real process ---------------------------------------------------------------------------------------------

enum StdinMessage {
    Write(String),
    End,
}

struct ChildProcess {
    stdin: mpsc::UnboundedSender<StdinMessage>,
    kill: Arc<Notify>,
}

impl PadProcess for ChildProcess {
    fn write_stdin(&self, chunk: &str) {
        // A closed channel is a process that is gone; its exit is reported on its own.
        let _ = self.stdin.send(StdinMessage::Write(chunk.to_string()));
    }

    fn end_stdin(&self) -> Result<()> {
        self.stdin
            .send(StdinMessage::End)
            .map_err(|_| anyhow!("the watcher's stdin is already closed"))
    }

    fn kill(&self) -> Result<()> {
        self.kill.notify_one();
        Ok(())
    }
}

/// Reports a stream as text (`stream.setEncoding('utf8')`), a line at a time: a line feed never lies inside a UTF-8
/// character, so no character is cut in two.
fn pump<R: AsyncRead + Unpin + Send + 'static>(
    handle: &Handle,
    stream: R,
    sink: PadEventSink,
    wrap: fn(String) -> PadProcessEvent,
) {
    handle.spawn(async move {
        let mut stream = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = stream.read_until(b'\n', &mut line).await;
            if !line.is_empty() {
                sink(wrap(String::from_utf8_lossy(&line).into_owned()));
            }
            if !matches!(read, Ok(n) if n > 0) {
                break;
            }
        }
    });
}

#[cfg(unix)]
fn signal_of(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    // PORT-NOTE: Node names the signal ('SIGTERM'); this gives its number.
    status.signal().map(|signal| format!("signal {signal}"))
}

#[cfg(not(unix))]
fn signal_of(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

/// `child_process.spawn` with three pipes, on the async runtime.
fn default_spawn(
    command: &str,
    args: &[String],
    options: &PadSpawnOptions,
    sink: PadEventSink,
) -> Result<Arc<dyn PadProcess>> {
    let handle = Handle::try_current()
        .map_err(|_| anyhow!("spawn {command}: no async runtime to read it on"))?;
    let mut cmd = tokio::process::Command::new(command);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    if options.windows_hide {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = options;
    let mut child = cmd
        .spawn()
        .map_err(|err| anyhow!("spawn {command}: {err}"))?;
    crate::util::child_job::end_with_playout(&child);

    if let Some(stdout) = child.stdout.take() {
        pump(&handle, stdout, sink.clone(), PadProcessEvent::Stdout);
    }
    if let Some(stderr) = child.stderr.take() {
        pump(&handle, stderr, sink.clone(), PadProcessEvent::Stderr);
    }

    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<StdinMessage>();
    if let Some(mut stdin) = child.stdin.take() {
        let sink = sink.clone();
        handle.spawn(async move {
            while let Some(StdinMessage::Write(chunk)) = stdin_rx.recv().await {
                let written = async {
                    stdin.write_all(chunk.as_bytes()).await?;
                    stdin.flush().await
                }
                .await;
                if let Err(err) = written {
                    sink(PadProcessEvent::StdinError(err.to_string()));
                    break;
                }
            }
            // The pipe closes here: the script's watch thread sees the end of its stdin and exits.
            let _ = stdin.shutdown().await;
        });
    }

    let kill = Arc::new(Notify::new());
    let killed = kill.clone();
    handle.spawn(async move {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = killed.notified() => {
                let _ = child.start_kill();
                child.wait().await
            }
        };
        sink(match status {
            Ok(status) => PadProcessEvent::Exit {
                code: status.code(),
                signal: signal_of(&status),
            },
            Err(err) => PadProcessEvent::Error(err.to_string()),
        });
    });

    Ok(Arc::new(ChildProcess {
        stdin: stdin_tx,
        kill,
    }))
}

// --- timers -------------------------------------------------------------------------------------------------------

/// A restart that is waited for.
struct Timer {
    cancelled: Arc<AtomicBool>,
}

impl Timer {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// `setTimeout(f, ms)`: on the async runtime when there is one (tests pause its clock), else on a thread. `f` is told
/// through the flag whether the timer was cleared meanwhile.
fn set_timeout(
    runtime: Option<&Handle>,
    ms: u64,
    f: impl FnOnce(&AtomicBool) + Send + 'static,
) -> Timer {
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let wait = Duration::from_millis(ms);
    match runtime {
        Some(handle) => {
            handle.spawn(async move {
                tokio::time::sleep(wait).await;
                f(&flag);
            });
        }
        None => {
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                f(&flag);
            });
        }
    }
    Timer { cancelled }
}

// --- the watcher --------------------------------------------------------------------------------------------------

#[derive(Default)]
struct SessionData {
    buffer: String,
    stderr: String,
    ended: bool,
}

/// One powershell.exe.
struct Session {
    /// The run it was started for (see [`State::epoch`]).
    epoch: u64,
    proc: Mutex<Option<Arc<dyn PadProcess>>>,
    data: Mutex<SessionData>,
    /// What saw the touch last, for the log: `' (mouse hook)'`, `' (raw input)'` or nothing.
    source: Arc<Mutex<&'static str>>,
    recognizer: SwipeRecognizer,
}

struct State {
    wanted: bool,
    /// Counts the times the watcher was switched on or off.
    // PORT-NOTE: added, as in pad_reader.rs. TypeScript handled a process's end in one go; here the watcher can be
    // switched off and on again from another thread in the middle of it, and that end must not count as a failed
    // start of the new run (nor plan a restart for it).
    epoch: u64,
    current: Option<Arc<Session>>,
    restarts: u32,
    restart_timer: Option<Timer>,
    /// The runtime the watcher was made or last switched on: where its process and its timers run.
    runtime: Option<Handle>,
}

impl State {
    /// The run `epoch` was not switched off (nor off and on again).
    fn is_live(&self, epoch: u64) -> bool {
        self.wanted && self.epoch == epoch
    }
}

struct Inner {
    log: Logger,
    on_swipe: Arc<dyn Fn() + Send + Sync>,
    spawn: PadSpawn,
    /// Held while the watcher starts or stops, which the TypeScript did with nothing in between. Never held while a
    /// process event is handled, so a swipe's callback may switch the watcher off.
    control: Mutex<()>,
    state: Mutex<State>,
}

impl Inner {
    /// Start the process. The caller holds `control`.
    fn launch(self: &Arc<Self>) {
        let (epoch, runtime) = {
            let mut state = self.state.lock();
            state.restart_timer = None;
            if !state.wanted || state.current.is_some() {
                return;
            }
            (state.epoch, state.runtime.clone())
        };
        let source: Arc<Mutex<&'static str>> = Arc::default();
        let recognizer = create_swipe_recognizer({
            let (log, on_swipe, source) = (self.log.clone(), self.on_swipe.clone(), source.clone());
            move || {
                let source = *source.lock();
                log.info(format!("swipe from the left{source}: opening the overlay"));
                on_swipe();
            }
        });
        let session = Arc::new(Session {
            epoch,
            proc: Mutex::new(None),
            data: Mutex::default(),
            source,
            recognizer,
        });
        // Weak on both sides: neither a process that lingers nor its pipes keep the watcher (or a session it has
        // let go of, whose events no longer count) alive.
        let watcher = Arc::downgrade(self);
        let of_session = Arc::downgrade(&session);
        let sink: PadEventSink = Arc::new(move |event| {
            if let (Some(watcher), Some(session)) = (watcher.upgrade(), of_session.upgrade()) {
                watcher.on_event(&session, event);
            }
        });
        let args = [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            "-",
        ]
        .map(str::to_string);
        let spawned = {
            // Settings can change on any thread: the process belongs to the watcher's runtime all the same.
            let _entered = runtime.as_ref().map(|handle| handle.enter());
            (self.spawn)(
                "powershell.exe",
                &args,
                &PadSpawnOptions { windows_hide: true },
                sink,
            )
        };
        let proc = match spawned {
            Ok(proc) => proc,
            Err(err) => {
                self.on_ended(epoch, None, &err.to_string());
                return;
            }
        };
        *session.proc.lock() = Some(proc.clone());
        {
            let mut state = self.state.lock();
            // PORT-NOTE: a real process reports from other threads, so it can have ended (and been counted) before
            // spawn returned; Node only ever delivered its events later.
            if session.data.lock().ended {
                return;
            }
            state.current = Some(session);
        }
        proc.write_stdin(&format!(
            "{}\r\n",
            touch_swipe_script(None).replace('\n', "\r\n")
        ));
    }

    fn on_event(self: &Arc<Self>, session: &Arc<Session>, event: PadProcessEvent) {
        match event {
            PadProcessEvent::Stdout(chunk) => {
                let lines: Vec<String> = {
                    let mut data = session.data.lock();
                    if data.ended {
                        return;
                    }
                    data.buffer.push_str(&chunk);
                    let mut lines = Vec::new();
                    while let Some(nl) = data.buffer.find('\n') {
                        let rest = data.buffer.split_off(nl + 1);
                        lines.push(std::mem::replace(&mut data.buffer, rest));
                    }
                    lines
                };
                for line in lines {
                    // PORT-NOTE: a line only counts while its process does. In TypeScript the lines left in a chunk
                    // still counted after a swipe's callback had switched the watcher off; here it can also be
                    // switched off by another thread between two lines.
                    if session.data.lock().ended {
                        return;
                    }
                    if let Some(line) = parse_touch_line(&line) {
                        self.on_line(session, &line);
                    }
                }
            }
            PadProcessEvent::Stderr(chunk) => {
                let mut data = session.data.lock();
                if data.stderr.len() < 4096 {
                    data.stderr.push_str(&chunk);
                }
            }
            PadProcessEvent::StdinError(message) => self
                .log
                .debug(format!("touch watcher stdin error: {message}")),
            PadProcessEvent::Error(message) => self.end(session, &message),
            PadProcessEvent::Exit { code, signal } => {
                // Node reports a Windows exit code as unsigned (3221225794, not -1073741502).
                let what = code
                    .map(|code| (code as u32).to_string())
                    .or(signal)
                    .unwrap_or_else(|| "null".to_string());
                self.end(session, &format!("exited ({what})"));
            }
        }
    }

    fn on_line(&self, session: &Session, line: &TouchLine) {
        match line {
            TouchLine::Ready { touch } => {
                self.state.lock().restarts = 0;
                self.log.info(if *touch {
                    "touch watcher running"
                } else {
                    "no touchscreen: touch watcher idle"
                });
            }
            TouchLine::Info { text } => self.log.debug(format!("touch watcher: {text}")),
            _ => {
                if let TouchLine::Down { source, .. } = line {
                    *session.source.lock() = match source {
                        Some(TouchSource::Mouse) => " (mouse hook)",
                        Some(TouchSource::Raw) => " (raw input)",
                        None => "",
                    };
                }
                session.recognizer.feed(line);
            }
        }
    }

    /// The process is gone (counts once a session).
    fn end(self: &Arc<Self>, session: &Arc<Session>, reason: &str) {
        let stderr = {
            let mut data = session.data.lock();
            if data.ended {
                return;
            }
            data.ended = true;
            js_trim(&data.stderr)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        {
            let mut state = self.state.lock();
            if state
                .current
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, session))
            {
                state.current = None;
            }
        }
        self.on_ended(
            session.epoch,
            Some(stderr.as_str()).filter(|s| !s.is_empty()),
            reason,
        );
    }

    /// `epoch`: the run the process was started for. `stderr`: the first line of what it wrote there, if anything.
    fn on_ended(self: &Arc<Self>, epoch: u64, stderr: Option<&str>, reason: &str) {
        if !self.state.lock().is_live(epoch) {
            return;
        }
        self.log.warn(format!(
            "touch watcher {reason}{}",
            stderr.map(|s| format!(": {s}")).unwrap_or_default()
        ));
        let gave_up = {
            let mut state = self.state.lock();
            // set() may have come in from another thread since that was read: nothing is restarted then.
            if !state.is_live(epoch) {
                return;
            }
            let gave_up = state.restarts >= MAX_RESTARTS;
            if !gave_up {
                state.restarts += 1;
                let watcher = Arc::downgrade(self);
                let restart = move |cancelled: &AtomicBool| {
                    let Some(watcher) = watcher.upgrade() else {
                        return;
                    };
                    let _control = watcher.control.lock();
                    if !cancelled.load(Ordering::SeqCst) {
                        watcher.launch();
                    }
                };
                let timer = set_timeout(state.runtime.as_ref(), 1000 << state.restarts, restart);
                if let Some(old) = state.restart_timer.replace(timer) {
                    old.cancel();
                }
            }
            gave_up
        };
        if gave_up {
            self.log.error(
                "touch watcher gave up; swipes will not open the overlay until the next game",
            );
        }
    }

    /// End the process, killing it if it lingers. The caller holds `control`.
    fn stop(&self) {
        let (session, runtime) = {
            let mut state = self.state.lock();
            if let Some(timer) = state.restart_timer.take() {
                timer.cancel();
            }
            (state.current.take(), state.runtime.clone())
        };
        let Some(session) = session else {
            return;
        };
        if std::mem::replace(&mut session.data.lock().ended, true) {
            return;
        }
        let Some(proc) = session.proc.lock().take() else {
            return;
        };
        // Already gone is fine, here and below.
        let _ = proc.end_stdin();
        set_timeout(runtime.as_ref(), STOP_GRACE_MS, move |_| {
            let _ = proc.kill();
        });
    }
}

/// The touch watcher. Cheap to clone: every clone is the same watcher.
#[derive(Clone)]
pub struct TouchSwipeWatcher {
    inner: Arc<Inner>,
}

impl TouchSwipeWatcher {
    /// Run while `wanted` is true (no-op when already so).
    pub fn set(&self, wanted: bool) {
        let _control = self.inner.control.lock();
        {
            let mut state = self.inner.state.lock();
            if wanted == state.wanted {
                return;
            }
            state.wanted = wanted;
            state.epoch += 1;
            if wanted {
                state.restarts = 0;
                if let Ok(handle) = Handle::try_current() {
                    state.runtime = Some(handle);
                }
            }
        }
        if wanted {
            self.inner.launch();
        } else {
            self.inner.stop();
        }
    }

    pub fn running(&self) -> bool {
        self.inner.state.lock().current.is_some()
    }

    pub fn dispose(&self) {
        let _control = self.inner.control.lock();
        {
            let mut state = self.inner.state.lock();
            state.wanted = false;
            state.epoch += 1;
        }
        self.inner.stop();
    }
}

pub fn create_touch_swipe_watcher(deps: TouchSwipeDeps) -> TouchSwipeWatcher {
    let TouchSwipeDeps {
        log,
        on_swipe,
        spawn,
    } = deps;
    let spawn: PadSpawn = match spawn {
        Some(spawn) => spawn,
        None => Arc::new(default_spawn),
    };
    TouchSwipeWatcher {
        inner: Arc::new(Inner {
            log,
            on_swipe,
            spawn,
            control: Mutex::new(()),
            state: Mutex::new(State {
                wanted: false,
                epoch: 0,
                current: None,
                restarts: 0,
                restart_timer: None,
                runtime: Handle::try_current().ok(),
            }),
        }),
    }
}
