//! `cargo xtask ingame-harness [--exclusive] [--verbose]` (the port of scripts/ingame-harness.mjs).
//!
//! End-to-end check of PlayOut's in-game overlay (the playout-ingame-* crates): this command plays PlayOut's part.
//! It starts the test game (PlayOutIngameTest.exe), probes and injects it with PlayOutIngame64.exe, serves the
//! named pipe (the same framing as PlayOut's overlay::ingame::protocol, written out again here so that the
//! harness does not share code with what it tests) and walks the protocol: HELLO, SHOW + FRAME -> PRESENTING (and
//! the drawn pixel), HIDE -> HIDDEN, the hold loop (the game's loop stops, Present goes on), the pipe dropped
//! (the game survives, dormant), a second inject (reconnect) and DETACH, then `watch`.
//!
//!   cargo xtask ingame-harness              windowed (SHOW carries the test-only "anyMode": true)
//!   cargo xtask ingame-harness --exclusive  a short run in exclusive full screen (no anyMode)
//!
//! Needs the build (cargo xtask build-ingame-helper): resources/ingame and target/release/PlayOutIngameTest.exe.
//! Windows only, as the overlay is.

use serde_json::Value;

// ---- framing (PROTOCOL.md, section 2) ----------------------------------------------------------------------------

pub const HELLO: u32 = 1;
pub const RESIZE: u32 = 2;
pub const PRESENTING: u32 = 3;
pub const FAULT: u32 = 4;
pub const LOG: u32 = 5;
pub const PONG: u32 = 6;
pub const UNSUPPORTED: u32 = 7;
pub const HIDDEN: u32 = 8;
pub const SHOW: u32 = 101;
pub const HIDE: u32 = 102;
pub const FRAME: u32 = 103;
pub const PING: u32 = 104;
pub const INPUT_RELEASE: u32 = 105;
pub const DETACH: u32 = 106;

/// The name of a message the DLL sends, or its number.
pub fn name_of(kind: u32) -> String {
    match kind {
        HELLO => "HELLO".into(),
        RESIZE => "RESIZE".into(),
        PRESENTING => "PRESENTING".into(),
        FAULT => "FAULT".into(),
        LOG => "LOG".into(),
        PONG => "PONG".into(),
        UNSUPPORTED => "UNSUPPORTED".into(),
        HIDDEN => "HIDDEN".into(),
        other => other.to_string(),
    }
}

/// A message: its type and its payload's length (little-endian u32 each), then the payload.
pub fn encode(kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// A message whose payload is JSON; an object without keys is sent as no payload at all.
pub fn encode_json(kind: u32, value: &Value) -> Vec<u8> {
    let empty = value.as_object().is_none_or(|map| map.is_empty());
    let text = if empty {
        String::new()
    } else {
        crate::js::stringify(value, 0)
    };
    encode(kind, text.as_bytes())
}

/// `Math.round` for the non-negative values used here.
fn round(x: f64) -> u8 {
    (x + 0.5).floor() as u8
}

/// A full-size FRAME: a semi-transparent vertical gradient with an opaque magenta box in the middle
/// (premultiplied BGRA).
pub fn encode_frame(width: u32, height: u32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let mut pixels = vec![0u8; w * h * 4];
    let (x0, x1) = (f64::from(width) / 2.0 - 60.0, f64::from(width) / 2.0 + 60.0);
    let (y0, y1) = (
        f64::from(height) / 2.0 - 60.0,
        f64::from(height) / 2.0 + 60.0,
    );
    for y in 0..h {
        let alpha = round((y as f64 / f64::from(height)) * 160.0);
        for x in 0..w {
            let i = (y * w + x) * 4;
            let (fx, fy) = (x as f64, y as f64);
            if fx >= x0 && fx < x1 && fy >= y0 && fy < y1 {
                pixels[i] = 255; // B
                pixels[i + 1] = 0; // G
                pixels[i + 2] = 255; // R
                pixels[i + 3] = 255; // A
            } else {
                pixels[i] = alpha; // blue, premultiplied: value <= alpha
                pixels[i + 1] = round(f64::from(alpha) * 0.3);
                pixels[i + 2] = 0;
                pixels[i + 3] = alpha;
            }
        }
    }
    let mut payload = Vec::with_capacity(24 + pixels.len());
    for value in [0, 0, width, height, width, height] {
        payload.extend_from_slice(&value.to_le_bytes());
    }
    payload.extend_from_slice(&pixels);
    encode(FRAME, &payload)
}

/// A message read from the pipe.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub kind: u32,
    pub json: Value,
}

/// Splits the pipe's bytes into messages.
#[derive(Debug, Default)]
pub struct Reader {
    buffer: Vec<u8>,
}

impl Reader {
    /// Add a chunk; returns the messages that are now complete.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Message>, String> {
        self.buffer.extend_from_slice(chunk);
        let mut out = Vec::new();
        while self.buffer.len() >= 8 {
            let kind = u32::from_le_bytes([
                self.buffer[0],
                self.buffer[1],
                self.buffer[2],
                self.buffer[3],
            ]);
            let length = u32::from_le_bytes([
                self.buffer[4],
                self.buffer[5],
                self.buffer[6],
                self.buffer[7],
            ]) as usize;
            if length > 64 * 1024 * 1024 {
                return Err("payload too large".to_string());
            }
            if self.buffer.len() < 8 + length {
                break;
            }
            let json = if length == 0 {
                Value::Object(Default::default())
            } else {
                serde_json::from_slice(&self.buffer[8..8 + length])
                    .map_err(|e| format!("bad payload: {e}"))?
            };
            out.push(Message { kind, json });
            self.buffer.drain(..8 + length);
        }
        Ok(out)
    }
}

/// Whether the test game's centre pixel (RRGGBBAA) is the FRAME's magenta box: `/^f[a-f0-9]0[0-9a-f]f[a-f0-9]ff$/`.
pub fn is_magenta(pixel: Option<&str>) -> bool {
    let p = pixel.unwrap_or("").as_bytes();
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    p.len() == 8
        && p[0] == b'f'
        && hex(p[1])
        && p[2] == b'0'
        && hex(p[3])
        && p[4] == b'f'
        && hex(p[5])
        && &p[6..] == b"ff"
}

/// The last line of a helper's output and its JSON (`None` when it is not JSON).
pub fn last_line(stdout: &str) -> (String, Option<Value>) {
    let line = stdout
        .trim()
        .split('\n')
        .next_back()
        .unwrap_or("")
        .trim_end_matches('\r')
        .to_string();
    let json = serde_json::from_str(&line).ok();
    (line, json)
}

/// The command. `Ok(false)`: a check failed.
#[cfg(not(windows))]
pub async fn run(_root: &std::path::Path, _args: &[String]) -> anyhow::Result<bool> {
    anyhow::bail!("ingame-harness: the in-game overlay is a Windows feature; run this on Windows")
}

#[cfg(windows)]
pub use windows_run::run;

#[cfg(windows)]
mod windows_run {
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use anyhow::{anyhow, bail, Context, Result};
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;
    use tokio::sync::{mpsc, oneshot, watch, Notify};

    use super::*;

    /// CREATE_NO_WINDOW: the helper gets no console window (`windowsHide`).
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn random_hex(bytes: usize) -> String {
        (0..bytes)
            .map(|_| format!("{:02x}", rand::random::<u8>()))
            .collect()
    }

    fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct Checks {
        results: Vec<(String, bool)>,
    }

    impl Checks {
        fn check(&mut self, name: &str, ok: bool, detail: &str) {
            self.results.push((name.to_string(), ok));
            let detail = if detail.is_empty() {
                String::new()
            } else {
                format!("  ({detail})")
            };
            println!("{}  {name}{detail}", if ok { "PASS" } else { "FAIL" });
        }
    }

    struct Paths {
        helper: PathBuf,
        dll: PathBuf,
        test_app: PathBuf,
    }

    struct HelperRun {
        code: i32,
        json: Option<Value>,
        line: String,
    }

    async fn run_helper(paths: &Paths, args: &[String]) -> HelperRun {
        let output = tokio::process::Command::new(&paths.helper)
            .args(args)
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .await;
        match output {
            Ok(output) => {
                let (line, json) = last_line(&String::from_utf8_lossy(&output.stdout));
                HelperRun {
                    code: output.status.code().unwrap_or(0),
                    json,
                    line,
                }
            }
            // The helper could not be started: no line, no JSON (the checks that follow fail on it).
            Err(_) => HelperRun {
                code: 1,
                json: None,
                line: String::new(),
            },
        }
    }

    /// The test game: its JSON stat lines as they arrive.
    struct Game {
        pid: u32,
        count: watch::Receiver<usize>,
        stats: Arc<Mutex<Vec<Value>>>,
        exited: Arc<Mutex<Option<i32>>>,
        exit_seen: Arc<Notify>,
        kill: Option<oneshot::Sender<()>>,
    }

    impl Game {
        fn start(paths: &Paths, exclusive: bool, verbose: bool, seconds: u32) -> Result<Game> {
            let mut child = tokio::process::Command::new(&paths.test_app)
                .args([
                    if exclusive {
                        "--exclusive"
                    } else {
                        "--windowed"
                    },
                    "--seconds",
                    &seconds.to_string(),
                    "--readback",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("cannot start {}", paths.test_app.display()))?;
            let pid = child
                .id()
                .ok_or_else(|| anyhow!("the test game ended at once"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("the test game has no output"))?;
            let stats = Arc::new(Mutex::new(Vec::new()));
            let (count_tx, count) = watch::channel(0usize);
            let lines_stats = stats.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim_end_matches('\r');
                    if line.is_empty() {
                        continue;
                    }
                    // PORT-NOTE: a line that is not JSON is shown and skipped (the original's JSON.parse threw,
                    // ending the run without a result).
                    match serde_json::from_str::<Value>(line) {
                        Ok(stat) => {
                            if verbose {
                                println!("      game {line}");
                            }
                            let total = {
                                let mut stats = lock(&lines_stats);
                                stats.push(stat);
                                stats.len()
                            };
                            let _ = count_tx.send(total);
                        }
                        Err(_) => println!("      game (not JSON) {line}"),
                    }
                }
            });
            let exited = Arc::new(Mutex::new(None));
            let exit_seen = Arc::new(Notify::new());
            let (kill, mut killed) = oneshot::channel::<()>();
            let (task_exited, task_seen) = (exited.clone(), exit_seen.clone());
            tokio::spawn(async move {
                let status = tokio::select! {
                    status = child.wait() => status,
                    _ = &mut killed => {
                        let _ = child.start_kill();
                        child.wait().await
                    }
                };
                *lock(&task_exited) = Some(status.ok().and_then(|s| s.code()).unwrap_or(-1));
                task_seen.notify_waiters();
            });
            Ok(Game {
                pid,
                count,
                stats,
                exited,
                exit_seen,
                kill: Some(kill),
            })
        }

        fn exited(&self) -> Option<i32> {
            *lock(&self.exited)
        }

        /// The next stat line the game prints from now on.
        ///
        /// PORT-NOTE: fails when the game has ended (the original waited for ever).
        async fn next(&mut self) -> Result<Value> {
            let seen = *self.count.borrow_and_update();
            loop {
                let ended = self.exit_seen.notified();
                tokio::pin!(ended);
                ended.as_mut().enable();
                if *self.count.borrow_and_update() > seen {
                    break;
                }
                if self.exited().is_some() {
                    // The lines printed just before the exit may still be on their way.
                    if tokio::time::timeout(Duration::from_millis(500), self.count.changed())
                        .await
                        .is_err()
                    {
                        bail!(
                            "the test game ended (exit code {:?}) while a stat line was awaited",
                            self.exited()
                        );
                    }
                    continue;
                }
                tokio::select! {
                    changed = self.count.changed() => {
                        if changed.is_err() && *self.count.borrow() <= seen {
                            bail!("the test game's output ended while a stat line was awaited");
                        }
                    }
                    _ = &mut ended => {}
                }
            }
            lock(&self.stats)
                .get(seen)
                .cloned()
                .ok_or_else(|| anyhow!("no stat line"))
        }

        async fn wait_exit(&self) -> Option<i32> {
            loop {
                let ended = self.exit_seen.notified();
                tokio::pin!(ended);
                ended.as_mut().enable();
                if let Some(code) = self.exited() {
                    return Some(code);
                }
                ended.await;
            }
        }

        fn kill(&mut self) {
            if let Some(kill) = self.kill.take() {
                let _ = kill.send(());
            }
        }
    }

    #[derive(Default)]
    struct Shared {
        messages: Mutex<Vec<Message>>,
        pending: Mutex<Vec<Message>>,
        changed: Notify,
        connected: AtomicBool,
        closed: AtomicBool,
        pinging: AtomicBool,
        pongs: AtomicUsize,
        /// A payload the framing refused: the run fails.
        broken: AtomicBool,
    }

    /// PlayOut's pipe server: one connection, its messages, waits for a given type.
    struct Server {
        name: String,
        token: String,
        shared: Arc<Shared>,
        outgoing: mpsc::UnboundedSender<Vec<u8>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        /// Create the pipe and start serving it (the original's `startServer` + `listen`).
        fn start() -> Result<Server> {
            let name = format!(r"\\.\pipe\PlayOut-ingame-{}", random_hex(16));
            let token = random_hex(32);
            let pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&name)
                .with_context(|| format!("cannot create the pipe {name}"))?;
            let shared = Arc::new(Shared::default());
            let (outgoing, mut queue) = mpsc::unbounded_channel::<Vec<u8>>();
            let s = shared.clone();
            let task = tokio::spawn(async move {
                if pipe.connect().await.is_err() {
                    return;
                }
                s.connected.store(true, Ordering::SeqCst);
                let (mut read, mut write) = tokio::io::split(pipe);
                let mut reader = Reader::default();
                let mut chunk = vec![0u8; 64 * 1024];
                let mut ping = tokio::time::interval(Duration::from_millis(500));
                ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        read = read.read(&mut chunk) => {
                            let n = match read {
                                Ok(n) if n > 0 => n,
                                _ => break,
                            };
                            let messages = match reader.push(&chunk[..n]) {
                                Ok(messages) => messages,
                                Err(problem) => {
                                    println!("      pipe: {problem}");
                                    s.broken.store(true, Ordering::SeqCst);
                                    break;
                                }
                            };
                            for m in messages {
                                if m.kind == LOG {
                                    println!(
                                        "      dll {}: {}",
                                        crate::js::js_string(m.json.get("level")),
                                        crate::js::js_string(m.json.get("message"))
                                    );
                                } else if m.kind == PONG {
                                    s.pongs.fetch_add(1, Ordering::SeqCst);
                                } else {
                                    println!("      <- {} {}", name_of(m.kind), crate::js::stringify(&m.json, 0));
                                    lock(&s.pending).push(m.clone());
                                }
                                lock(&s.messages).push(m);
                            }
                            s.changed.notify_waiters();
                        }
                        Some(bytes) = queue.recv() => {
                            if write.write_all(&bytes).await.is_err() {
                                break;
                            }
                        }
                        _ = ping.tick() => {
                            if s.pinging.load(Ordering::SeqCst)
                                && write.write_all(&encode_json(PING, &json!({}))).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                s.closed.store(true, Ordering::SeqCst);
                s.pinging.store(false, Ordering::SeqCst);
                s.changed.notify_waiters();
            });
            Ok(Server {
                name,
                token,
                shared,
                outgoing,
                task,
            })
        }

        /// Send a message; dropped when the DLL is not connected.
        fn send(&self, bytes: Vec<u8>) {
            if self.shared.connected.load(Ordering::SeqCst) && !self.closed() {
                let _ = self.outgoing.send(bytes);
            }
        }

        fn closed(&self) -> bool {
            self.shared.closed.load(Ordering::SeqCst)
        }

        fn pongs(&self) -> usize {
            self.shared.pongs.load(Ordering::SeqCst)
        }

        /// The next message of `kind` (one that arrived before anyone waited for it counts), or `None` after
        /// `ms` or once the pipe is closed.
        async fn wait(&self, kind: u32, ms: u64) -> Option<Message> {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
            loop {
                let changed = self.shared.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let mut pending = lock(&self.shared.pending);
                    if let Some(at) = pending.iter().position(|m| m.kind == kind) {
                        return Some(pending.remove(at));
                    }
                }
                if self.closed() {
                    return None;
                }
                tokio::select! {
                    _ = &mut changed => {}
                    _ = tokio::time::sleep_until(deadline) => return None,
                }
            }
        }

        fn start_pings(&self) {
            self.shared.pinging.store(true, Ordering::SeqCst);
        }

        fn stop_pings(&self) {
            self.shared.pinging.store(false, Ordering::SeqCst);
        }

        /// Whether the DLL reported a FAULT or UNSUPPORTED (or sent something the framing refused).
        fn faulted(&self) -> bool {
            self.shared.broken.load(Ordering::SeqCst)
                || lock(&self.shared.messages)
                    .iter()
                    .any(|m| m.kind == FAULT || m.kind == UNSUPPORTED)
        }

        /// Drop the connection and the pipe.
        fn stop(&self) {
            self.stop_pings();
            self.task.abort();
        }
    }

    async fn inject_into(paths: &Paths, pid: u32, server: &Server) -> HelperRun {
        let args: Vec<String> = [
            "inject",
            "--pid",
            &pid.to_string(),
            "--dll",
            &paths.dll.to_string_lossy(),
            "--pipe",
            &server.name,
            "--token",
            &server.token,
            "--playout-pid",
            &std::process::id().to_string(),
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        let r = run_helper(paths, &args).await;
        println!("      inject: {}", r.line);
        r
    }

    async fn wait_hello(server: &Server, pid: u32) -> (Option<Message>, bool) {
        let hello = server.wait(HELLO, 8000).await;
        let ok = hello.as_ref().is_some_and(|h| {
            h.json.get("token").and_then(Value::as_str) == Some(server.token.as_str())
                && h.json.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
                && h.json.get("proto").and_then(Value::as_u64) == Some(1)
        });
        (hello, ok)
    }

    fn number(value: &Value, key: &str) -> i64 {
        value.get(key).and_then(Value::as_f64).unwrap_or(f64::NAN) as i64
    }

    fn pixel(value: &Value) -> Option<&str> {
        value.get("pixel").and_then(Value::as_str)
    }

    fn held(message: &Option<Message>) -> Option<bool> {
        message
            .as_ref()
            .and_then(|m| m.json.get("held"))
            .and_then(Value::as_bool)
    }

    /// `resize?.json.width || hello?.json.width || fallback`
    fn size_of(resize: &Option<Message>, hello: &Option<Message>, key: &str, fallback: u32) -> u32 {
        let of = |m: &Option<Message>| {
            m.as_ref()
                .and_then(|m| m.json.get(key))
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .map(|n| n as u32)
        };
        of(resize).or_else(|| of(hello)).unwrap_or(fallback)
    }

    fn show(hold: bool, exclusive: bool) -> Vec<u8> {
        encode_json(
            SHOW,
            &if exclusive {
                json!({ "hold": hold })
            } else {
                json!({ "hold": hold, "anyMode": true })
            },
        )
    }

    async fn walk(
        paths: &Paths,
        exclusive: bool,
        verbose: bool,
        checks: &mut Checks,
    ) -> Result<()> {
        for file in [&paths.helper, &paths.dll, &paths.test_app] {
            if !file.exists() {
                bail!(
                    "{} is missing: run cargo xtask build-ingame-helper",
                    file.display()
                );
            }
        }
        println!(
            "ingame-harness: {} run",
            if exclusive {
                "EXCLUSIVE full screen"
            } else {
                "windowed"
            }
        );
        let mut game = Game::start(paths, exclusive, verbose, if exclusive { 11 } else { 40 })?;
        let pid = game.pid;
        game.next().await?;

        let probe = run_helper(paths, &["probe".into(), "--pid".into(), pid.to_string()]).await;
        println!("      probe: {}", probe.line);
        let flag = |json: &Value, key: &str| crate::js::js_truthy(json.get(key));
        let list_has = |json: &Value, key: &str, item: &str| {
            json.get(key)
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|v| v == item))
        };
        checks.check(
            "probe: x64, not elevated/protected, no anti-cheat, d3d11 + dxgi, not injected",
            probe.code == 0
                && probe.json.as_ref().is_some_and(|j| {
                    flag(j, "ok")
                        && j.get("arch").and_then(Value::as_str) == Some("x64")
                        && !flag(j, "elevated")
                        && !flag(j, "protected")
                        && !flag(j, "appContainer")
                        && j.get("antiCheat")
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty)
                        && list_has(j, "graphics", "d3d11")
                        && list_has(j, "graphics", "dxgi")
                        && !flag(j, "injected")
                }),
            "",
        );

        // ---- session 1 ----
        let s1 = Server::start()?;
        let inject = inject_into(paths, pid, &s1).await;
        let step = |r: &HelperRun, step: &str| {
            r.json.as_ref().is_some_and(|j| {
                j.get("ok") == Some(&Value::Bool(true))
                    && j.get("step").and_then(Value::as_str) == Some(step)
            })
        };
        checks.check("inject: ok, step done", step(&inject, "done"), "");
        let (hello1, hello1_ok) = wait_hello(&s1, pid).await;
        checks.check("HELLO: token, pid and protocol match", hello1_ok, "");
        s1.start_pings();
        let resize = s1.wait(RESIZE, 2000).await;
        let width = size_of(&resize, &hello1, "width", 1280);
        let height = size_of(&resize, &hello1, "height", 720);
        checks.check(
            "RESIZE after the first Present",
            resize.is_some(),
            &resize
                .as_ref()
                .map(|r| crate::js::stringify(&r.json, 0))
                .unwrap_or_else(|| "none".into()),
        );
        if exclusive {
            checks.check(
                "exclusive: GetFullscreenState TRUE",
                resize.as_ref().and_then(|r| r.json.get("exclusive")) == Some(&Value::Bool(true)),
                "",
            );
        }

        // SHOW (game keeps running) + FRAME -> PRESENTING, pixel drawn.
        s1.send(show(false, exclusive));
        s1.send(encode_frame(width, height));
        let presenting = s1.wait(PRESENTING, 3000).await;
        checks.check(
            "SHOW {hold:false} -> PRESENTING {held:false}",
            held(&presenting) == Some(false),
            "",
        );
        game.next().await?;
        let shown = game.next().await?;
        checks.check(
            "the overlay is drawn (centre pixel is the FRAME box)",
            is_magenta(pixel(&shown)),
            &format!("pixel {}", crate::js::js_string(shown.get("pixel"))),
        );

        s1.send(encode_json(HIDE, &json!({})));
        checks.check("HIDE -> HIDDEN", s1.wait(HIDDEN, 2000).await.is_some(), "");
        game.next().await?;
        let hidden = game.next().await?;
        checks.check(
            "after HIDE the overlay is gone",
            !is_magenta(pixel(&hidden)),
            &format!("pixel {}", crate::js::js_string(hidden.get("pixel"))),
        );

        // SHOW {hold:true}: the game's loop stops, Present goes on.
        s1.send(show(true, exclusive));
        let holding = s1.wait(PRESENTING, 3000).await;
        checks.check(
            "SHOW {hold:true} -> PRESENTING {held:true}",
            held(&holding) == Some(true),
            "",
        );
        let h0 = game.next().await?;
        let h2 = game.next().await?;
        let (ticks, presents) = (
            number(&h2, "loopTicks") - number(&h0, "loopTicks"),
            number(&h2, "presents") - number(&h0, "presents"),
        );
        checks.check(
            "hold loop: loopTicks stop, presents go on",
            ticks <= 1 && presents >= 20,
            &format!("loopTicks +{ticks}, presents +{presents}"),
        );
        s1.send(encode_json(HIDE, &json!({})));
        checks.check(
            "HIDE ends the hold -> HIDDEN",
            s1.wait(HIDDEN, 2000).await.is_some(),
            "",
        );
        let r0 = game.next().await?;
        let r1 = game.next().await?;
        let ticks = number(&r1, "loopTicks") - number(&r0, "loopTicks");
        checks.check(
            "the game loop runs again",
            ticks >= 20,
            &format!("loopTicks +{ticks}"),
        );
        s1.send(encode_json(INPUT_RELEASE, &json!({})));
        checks.check(
            "PONG answers PING",
            s1.pongs() > 0,
            &format!("{} PONGs", s1.pongs()),
        );

        if exclusive {
            s1.send(encode_json(DETACH, &json!({})));
            tokio::time::sleep(Duration::from_millis(500)).await;
            checks.check("DETACH closes the pipe", s1.closed(), "");
            checks.check("no FAULT or UNSUPPORTED", !s1.faulted(), "");
            s1.stop();
            let code = game.wait_exit().await;
            checks.check(
                "the game ran to its end",
                code == Some(0),
                &format!("exit code {code:?}"),
            );
            return Ok(());
        }

        // The pipe is dropped: the game survives with the DLL dormant.
        checks.check("no FAULT or UNSUPPORTED (session 1)", !s1.faulted(), "");
        s1.stop();
        let d0 = game.next().await?;
        let d1 = game.next().await?;
        let d2 = game.next().await?;
        let frames = number(&d2, "frames") - number(&d0, "frames");
        checks.check(
            "pipe lost: the game runs on (dormant)",
            game.exited().is_none()
                && frames >= 40
                && number(&d1, "frames") > number(&d0, "frames"),
            &format!("frames +{frames}"),
        );

        // ---- session 2: a second inject reconnects the dormant DLL ----
        let s2 = Server::start()?;
        let again = inject_into(paths, pid, &s2).await;
        checks.check(
            "second inject: ok, step already",
            step(&again, "already"),
            "",
        );
        let (_, hello2_ok) = wait_hello(&s2, pid).await;
        checks.check(
            "reconnect: HELLO on the new pipe with the new token",
            hello2_ok,
            "",
        );
        s2.start_pings();
        s2.send(encode_json(SHOW, &json!({ "hold": true, "anyMode": true })));
        checks.check(
            "reconnect: SHOW {hold:true} -> PRESENTING {held:true}",
            held(&s2.wait(PRESENTING, 3000).await) == Some(true),
            "",
        );
        // PlayOut stops answering (no PING): within ~2 s the DLL drops the pipe and lets the game go.
        s2.stop_pings();
        let w0 = Instant::now();
        while !s2.closed() && w0.elapsed() < Duration::from_millis(5000) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        checks.check(
            "missed heartbeat: the DLL closes the pipe",
            s2.closed(),
            &format!("{} ms", w0.elapsed().as_millis()),
        );
        game.next().await?;
        let m0 = game.next().await?;
        let m1 = game.next().await?;
        let ticks = number(&m1, "loopTicks") - number(&m0, "loopTicks");
        checks.check(
            "missed heartbeat: the hold ends",
            ticks >= 20,
            &format!("loopTicks +{ticks}"),
        );
        checks.check("no FAULT or UNSUPPORTED (session 2)", !s2.faulted(), "");
        s2.stop();

        // ---- session 3: reconnect again, then DETACH ----
        let s3 = Server::start()?;
        let third = inject_into(paths, pid, &s3).await;
        checks.check(
            "third inject: ok, step already",
            step(&third, "already"),
            "",
        );
        checks.check("reconnect: HELLO", wait_hello(&s3, pid).await.1, "");
        s3.start_pings();
        s3.send(encode_json(
            SHOW,
            &json!({ "hold": false, "anyMode": true }),
        ));
        checks.check(
            "reconnect: SHOW -> PRESENTING",
            held(&s3.wait(PRESENTING, 3000).await) == Some(false),
            "",
        );
        s3.send(encode_json(DETACH, &json!({})));
        tokio::time::sleep(Duration::from_millis(1000)).await;
        checks.check("DETACH closes the pipe", s3.closed(), "");
        checks.check("no FAULT or UNSUPPORTED (session 3)", !s3.faulted(), "");
        s3.stop();
        let e0 = game.next().await?;
        let e1 = game.next().await?;
        checks.check(
            "after DETACH the game runs on, overlay gone",
            number(&e1, "frames") > number(&e0, "frames") && !is_magenta(pixel(&e1)),
            "",
        );

        let probe2 = run_helper(paths, &["probe".into(), "--pid".into(), pid.to_string()]).await;
        checks.check(
            "probe: injected true",
            probe2.json.as_ref().and_then(|j| j.get("injected")) == Some(&Value::Bool(true)),
            "",
        );

        // `watch` reports the exit code when the game ends.
        let watch_args = ["watch".to_string(), "--pid".to_string(), pid.to_string()];
        let watching = run_helper(paths, &watch_args);
        tokio::pin!(watching);
        // Let `watch` start before the game is ended (the original slept 300 ms beside the running helper).
        let early = tokio::time::timeout(Duration::from_millis(300), &mut watching)
            .await
            .ok();
        game.kill();
        let watched = match early {
            Some(done) => done,
            None => watching.await,
        };
        println!("      watch: {}", watched.line);
        checks.check(
            "watch reports the exit code",
            watched.json.as_ref().is_some_and(|j| {
                j.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
                    && j.get("exitCode").is_some_and(Value::is_number)
            }),
            "",
        );
        Ok(())
    }

    /// The command. `Ok(false)`: a check failed.
    pub async fn run(root: &Path, args: &[String]) -> Result<bool> {
        let exclusive = args.iter().any(|a| a == "--exclusive");
        let verbose = args.iter().any(|a| a == "--verbose");
        let ingame = root.join("resources").join("ingame");
        let paths = Paths {
            helper: ingame.join("PlayOutIngame64.exe"),
            dll: ingame.join("PlayOutOverlay64.dll"),
            // The original's ingame-helper/build/PlayOutIngameTest.exe.
            test_app: crate::dist::release_dir(root, None).join("PlayOutIngameTest.exe"),
        };
        let mut checks = Checks {
            results: Vec::new(),
        };
        if let Err(err) = walk(&paths, exclusive, verbose, &mut checks).await {
            eprintln!("{err:#}");
            checks.results.push(("harness".to_string(), false));
        }
        let failed = checks.results.iter().filter(|(_, ok)| !ok).count();
        println!(
            "ingame-harness: {}/{} passed",
            checks.results.len() - failed,
            checks.results.len()
        );
        Ok(failed == 0)
    }
}

#[cfg(test)]
mod tests {
    // Not in the original (the harness is itself a test of the overlay): its framing, which must stay the
    // protocol's.
    use serde_json::json;

    use super::*;

    #[test]
    fn frames_messages_as_the_protocol_does() {
        assert_eq!(encode(PING, &[]), vec![104, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            encode_json(HIDE, &json!({})),
            vec![102, 0, 0, 0, 0, 0, 0, 0]
        );
        let show = encode_json(SHOW, &json!({ "hold": false, "anyMode": true }));
        assert_eq!(&show[..8], &[101, 0, 0, 0, 29, 0, 0, 0]);
        assert_eq!(&show[8..], br#"{"hold":false,"anyMode":true}"#);
    }

    #[test]
    fn the_reader_joins_split_chunks_and_refuses_a_huge_payload() {
        let mut reader = Reader::default();
        let mut bytes = encode_json(HELLO, &json!({ "pid": 7 }));
        bytes.extend(encode(PONG, &[]));
        bytes.extend(encode_json(RESIZE, &json!({ "width": 1280 })));
        assert_eq!(reader.push(&bytes[..5]).unwrap(), vec![]);
        let first = reader.push(&bytes[5..20]).unwrap();
        assert_eq!(
            first,
            vec![Message {
                kind: HELLO,
                json: json!({ "pid": 7 })
            }]
        );
        let rest = reader.push(&bytes[20..]).unwrap();
        assert_eq!(
            rest,
            vec![
                Message {
                    kind: PONG,
                    json: json!({})
                },
                Message {
                    kind: RESIZE,
                    json: json!({ "width": 1280 })
                }
            ]
        );
        let mut huge = Vec::new();
        huge.extend_from_slice(&HELLO.to_le_bytes());
        huge.extend_from_slice(&(64u32 * 1024 * 1024 + 1).to_le_bytes());
        assert_eq!(
            Reader::default().push(&huge),
            Err("payload too large".to_string())
        );
        assert!(Reader::default()
            .push(&encode(HELLO, b"{ not json"))
            .is_err());
    }

    #[test]
    fn the_frame_is_a_gradient_with_a_magenta_box_in_the_middle() {
        let frame = encode_frame(200, 160);
        assert_eq!(&frame[..4], &FRAME.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) as usize,
            24 + 200 * 160 * 4
        );
        let head: Vec<u32> = frame[8..32]
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(head, vec![0, 0, 200, 160, 200, 160]);
        let pixel = |x: usize, y: usize| {
            let at = 32 + (y * 200 + x) * 4;
            [frame[at], frame[at + 1], frame[at + 2], frame[at + 3]]
        };
        assert_eq!(pixel(100, 80), [255, 0, 255, 255]);
        assert_eq!(pixel(40, 20), [255, 0, 255, 255]);
        assert_eq!(pixel(39, 20), [20, 6, 0, 20]);
        assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
        // Row 150: alpha round(150 / 160 * 160) = 150, green round(45) = 45; premultiplied (value <= alpha).
        assert_eq!(pixel(0, 150), [150, 45, 0, 150]);
    }

    #[test]
    fn recognises_the_frames_magenta_and_a_helpers_last_line() {
        assert!(is_magenta(Some("ff00ffff")));
        assert!(is_magenta(Some("fa0bf9ff")));
        assert!(!is_magenta(Some("FF00FFFF")));
        assert!(!is_magenta(Some("ff00ff80")));
        assert!(!is_magenta(Some("1e1e2eff")));
        assert!(!is_magenta(None));
        let (line, json) = last_line("warming up\r\n{\"ok\":true,\"step\":\"done\"}\r\n");
        assert_eq!(line, "{\"ok\":true,\"step\":\"done\"}");
        assert_eq!(json, Some(json!({ "ok": true, "step": "done" })));
        assert_eq!(last_line("").1, None);
        assert_eq!(name_of(PRESENTING), "PRESENTING");
        assert_eq!(name_of(99), "99");
    }
}
