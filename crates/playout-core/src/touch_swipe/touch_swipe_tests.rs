//! Port of `src/main/touch-swipe/touch-swipe.test.ts`.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use parking_lot::Mutex;
use regex::Regex;
use sha2::{Digest, Sha256};
use tracing::Level;

use super::gesture::{create_swipe_recognizer, parse_touch_line, TouchLine, TouchSource};
use super::script::{touch_swipe_script, TOUCH_SWIPE_CS};
use super::watcher::{create_touch_swipe_watcher, TouchSwipeDeps, TouchSwipeWatcher};
use crate::logger::{create_logger, Logger};
use crate::native_host::pad_reader::{
    PadEventSink, PadProcess, PadProcessEvent, PadSpawn, PadSpawnOptions,
};

// --- the log (`{ debug: vi.fn(), info: vi.fn(), ... }`) -----------------------------------------------------------

type Lines = Arc<Mutex<Vec<(Level, String)>>>;

struct CaptureSubscriber(Lines);

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0.lock().push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// A logger whose lines are collected (on this thread) until the capture is dropped.
struct LogCapture {
    lines: Lines,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    fn has(&self, level: Level, text: &str) -> bool {
        self.lines
            .lock()
            .iter()
            .any(|(l, line)| *l == level && line == text)
    }

    fn any(&self, level: Level) -> bool {
        self.lines.lock().iter().any(|(l, _)| *l == level)
    }
}

fn capturing_logger() -> (Logger, LogCapture) {
    let log = create_logger("touch-swipe-test");
    let lines: Lines = Arc::default();
    let guard = tracing::subscriber::set_default(CaptureSubscriber(lines.clone()));
    (
        log,
        LogCapture {
            lines,
            _guard: guard,
        },
    )
}

// --- the process --------------------------------------------------------------------------------------------------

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

    fn exit(&self, code: i32) {
        (self.sink)(PadProcessEvent::Exit {
            code: Some(code),
            signal: None,
        });
    }
}

type Procs = Arc<Mutex<Vec<Arc<FakeProc>>>>;

fn fake_spawn() -> (PadSpawn, Procs) {
    let procs: Procs = Arc::default();
    let spawned = procs.clone();
    let spawn: PadSpawn = Arc::new(
        move |_command: &str, _args: &[String], _options: &PadSpawnOptions, sink: PadEventSink| {
            let p = Arc::new(FakeProc {
                sink,
                written: Mutex::default(),
                stdin_ended: AtomicBool::new(false),
                killed: AtomicBool::new(false),
            });
            spawned.lock().push(p.clone());
            let proc: Arc<dyn PadProcess> = p;
            Ok(proc)
        },
    );
    (spawn, procs)
}

fn nth(procs: &Procs, index: usize) -> Arc<FakeProc> {
    procs.lock()[index].clone()
}

/// A watcher over the fake process, and how often it called on_swipe.
fn watcher_with(log: Logger, spawn: PadSpawn) -> (TouchSwipeWatcher, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counted = count.clone();
    let w = create_touch_swipe_watcher(TouchSwipeDeps {
        log,
        on_swipe: Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }),
        spawn: Some(spawn),
    });
    (w, count)
}

/// `vi.advanceTimersByTime(ms)`: the paused clock moves on, and the timers that came due get to run.
async fn advance(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

fn line(text: &str) -> TouchLine {
    parse_touch_line(text).expect("a line of the watcher")
}

/// Feeds lines to a recognizer and counts the swipes.
fn swipes(lines: &[&str]) -> usize {
    let n = Arc::new(AtomicUsize::new(0));
    let counted = n.clone();
    let r = create_swipe_recognizer(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    for l in lines {
        r.feed(&line(l));
    }
    n.load(Ordering::SeqCst)
}

// describe('parseTouchLine')

#[test]
fn reads_every_kind_of_line_and_nothing_else() {
    assert_eq!(
        parse_touch_line("{\"ready\":true,\"touch\":true}\r"),
        Some(TouchLine::Ready { touch: true })
    );
    assert_eq!(
        parse_touch_line("{\"ready\":true,\"touch\":false}"),
        Some(TouchLine::Ready { touch: false })
    );
    assert_eq!(
        parse_touch_line("d 40 600 1920 1200 1234"),
        Some(TouchLine::Down {
            x: 40,
            y: 600,
            width: 1920,
            height: 1200,
            ms: 1234,
            source: None
        })
    );
    assert_eq!(
        parse_touch_line("m 300 610 1300\r"),
        Some(TouchLine::Move {
            x: 300,
            y: 610,
            ms: 1300
        })
    );
    assert_eq!(parse_touch_line("u 1400"), Some(TouchLine::Up { ms: 1400 }));
    assert_eq!(
        parse_touch_line("d 0 600 1920 1200 5 r"),
        Some(TouchLine::Down {
            x: 0,
            y: 600,
            width: 1920,
            height: 1200,
            ms: 5,
            source: Some(TouchSource::Raw)
        })
    );
    assert!(matches!(
        parse_touch_line("d 40 600 1920 1200 5 m\r"),
        Some(TouchLine::Down {
            source: Some(TouchSource::Mouse),
            ..
        })
    ));
    assert_eq!(
        parse_touch_line("{\"info\":\"raw touch input registered\"}"),
        Some(TouchLine::Info {
            text: "raw touch input registered".to_string()
        })
    );
    for bad in [
        "",
        "d 1 2 0 0 5",
        "d 1 2 3 4 5 x",
        "d 1 2 3 4 r",
        "m 1 2 3 r",
        "m 1 x 3",
        "u",
        "q 1",
        "{\"ready\":false}",
        "{\"info\":3}",
        "{oops",
        "Add-Type : error",
    ] {
        assert_eq!(parse_touch_line(bad), None, "{bad}");
    }
}

// describe('swipe from the left')

#[test]
fn fires_once_when_a_touch_near_the_left_edge_moves_right_far_enough() {
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0",
            "m 120 602 50",
            "m 240 605 100",
            "m 400 610 150",
            "u 200"
        ]),
        1
    );
}

#[test]
fn fires_before_the_finger_lifts_and_only_once_per_touch() {
    let n = Arc::new(AtomicUsize::new(0));
    let counted = n.clone();
    let r = create_swipe_recognizer(move || {
        counted.fetch_add(1, Ordering::SeqCst);
    });
    for l in ["d 40 600 1920 1200 0", "m 300 600 80"] {
        r.feed(&line(l));
    }
    assert_eq!(n.load(Ordering::SeqCst), 1);
    r.feed(&line("m 900 600 120"));
    assert_eq!(n.load(Ordering::SeqCst), 1);
}

#[test]
fn accepts_a_start_anywhere_in_the_left_half_right_at_the_edge_too() {
    assert_eq!(
        swipes(&["d 0 600 1920 1200 0 r", "m 250 600 100", "u 150"]),
        1
    );
    assert_eq!(
        swipes(&["d 700 600 1920 1200 0 r", "m 950 640 100", "u 150"]),
        1
    );
    assert_eq!(
        swipes(&["d 960 600 1920 1200 0", "m 1200 600 100", "u 150"]),
        1
    );
}

#[test]
fn fires_at_most_once_a_second_so_one_finger_seen_twice_opens_the_overlay_once() {
    // The mouse hook's copy of the stroke, then the raw input one cancelling and replacing it.
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0 m",
            "m 300 600 60",
            "u 70",
            "d 40 600 1920 1200 70 r",
            "m 320 600 90",
            "u 120"
        ]),
        1
    );
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0",
            "m 300 600 60",
            "u 100",
            "d 40 600 1920 1200 900",
            "m 300 600 1059"
        ]),
        1
    );
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0",
            "m 300 600 60",
            "u 100",
            "d 40 600 1920 1200 1000",
            "m 300 600 1060"
        ]),
        2
    );
}

#[test]
fn ignores_info_lines_in_a_stroke() {
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0",
            "{\"info\":\"touchscreen 1 is on DISPLAY1\"}",
            "m 300 600 60"
        ]),
        1
    );
}

#[test]
fn ignores_touches_that_start_too_far_in_go_too_short_too_slowly_or_too_steeply() {
    // half of 1920 = 960 px
    assert_eq!(
        swipes(&["d 961 600 1920 1200 0", "m 1600 600 100", "u 150"]),
        0
    );
    // 10% of 1920 = 192 px
    assert_eq!(
        swipes(&["d 40 600 1920 1200 0", "m 220 600 100", "u 150"]),
        0
    );
    assert_eq!(
        swipes(&["d 40 600 1920 1200 0", "m 600 600 1000", "u 1050"]),
        0
    );
    assert_eq!(
        swipes(&["d 40 600 1920 1200 0", "m 300 900 100", "u 150"]),
        0
    );
    // a leftward move
    assert_eq!(
        swipes(&["d 100 600 1920 1200 0", "m 0 600 100", "u 150"]),
        0
    );
}

#[test]
fn scales_with_the_monitor_and_needs_a_new_touch_after_a_lift() {
    assert_eq!(swipes(&["d 20 300 800 1280 0", "m 110 300 60", "u 90"]), 1);
    assert_eq!(swipes(&["d 40 600 1920 1200 0", "u 50", "m 600 600 60"]), 0);
    assert_eq!(
        swipes(&[
            "d 40 600 1920 1200 0",
            "{\"ready\":true,\"touch\":true}",
            "m 600 600 60"
        ]),
        0
    );
}

// describe('the script')

#[test]
fn only_looks_at_touch_never_swallows_input_and_ends_with_its_parent() {
    assert!(TOUCH_SWIPE_CS.contains("0xFF515780UL"));
    assert!(TOUCH_SWIPE_CS.contains("return CallNextHookEx("));
    assert!(TOUCH_SWIPE_CS.contains("Environment.Exit(0)"));
    // Raw input from touch screens (digitizer page, touch screen usage) in the background, passed on to DefWindowProc.
    assert!(TOUCH_SWIPE_CS.contains("UsagePage = 0x0D, Usage = 0x04, Flags = 0x100 | 0x2000"));
    assert!(TOUCH_SWIPE_CS.contains("return DefWindowProc(hwnd, msg, w, l);"));
    // Both sources accept the whole left half.
    assert!(TOUCH_SWIPE_CS
        .contains("rWanted = e.X * 2 <= e.W && OverForeground(e.L + e.X, e.T + e.Y);"));
    assert!(TOUCH_SWIPE_CS.contains("(e.X - mLeft) * 2 <= width"));
    // Nothing in the C# ends the here-string early.
    assert!(!TOUCH_SWIPE_CS.contains("\n'@"));
    // The here-string is followed by a blank line, or powershell -Command - never runs the Run line.
    assert!(touch_swipe_script(Some(1234)).contains("\n'@\n\n[PlayOutTouchSwipe]::Run(1234)"));
}

#[test]
fn starts_strokes_only_over_the_foreground_program_never_over_play_out() {
    // Raw input sees touches over every program on every screen: both sources check the window under the finger.
    assert!(TOUCH_SWIPE_CS.contains("return atPid != 0 && atPid == fgPid && atPid != ownPid;"));
    assert!(TOUCH_SWIPE_CS
        .contains("!rawMonitors.Contains(mon.ToInt64()) && OverForeground(e.X, e.Y);"));
    assert!(TOUCH_SWIPE_CS.contains("ownPid = (uint)playOutPid;"));
    // PlayOut's own process id is passed in (its main process owns its windows); a bad one becomes 0.
    assert!(touch_swipe_script(None)
        .contains(&format!("[PlayOutTouchSwipe]::Run({})", std::process::id())));
    assert!(touch_swipe_script(Some(-5)).contains("[PlayOutTouchSwipe]::Run(0)"));
    // PORT-NOTE: the original's other bad pid is NaN, which an i64 cannot hold
    // (notes/not-ported/core_touch_swipe_1.md); a number past the safe integers takes the same path.
    assert!(touch_swipe_script(Some(1 << 53)).contains("[PlayOutTouchSwipe]::Run(0)"));
}

#[test]
fn never_starts_a_stroke_from_a_palm() {
    // A contact with the confidence bit (0x0D/0x47) off blocks a stroke, like a second finger.
    assert!(TOUCH_SWIPE_CS
        .contains("HasUsage(bc, o, 0x47)) FingerFor(fingers, U16(bc, o + 6)).HasConf = true;"));
    assert!(TOUCH_SWIPE_CS.contains("if (!conf) d.Palms.Add(contact);"));
    assert!(TOUCH_SWIPE_CS
        .contains("if (count > 1 || d.Palms.Count > 0) { d.Blocked = true; return; }"));
    assert!(TOUCH_SWIPE_CS
        .contains("if (count > 1 || d.Palms.Contains(d.Tracked)) { Emit(d, UP, null, ms);"));
}

#[test]
fn keeps_raw_input_running_when_the_mouse_hook_cannot_be_installed() {
    let at = TOUCH_SWIPE_CS
        .find("if (hook == IntPtr.Zero) {")
        .expect("the hook's failure branch");
    let fail = &TOUCH_SWIPE_CS[at..];
    let shape =
        Regex::new(r"(?s)^if \(hook == IntPtr\.Zero\) \{.*?if \(!rawOk\) throw.*?raw\.Join\(\);")
            .unwrap();
    assert!(shape.is_match(fail));
    assert!(TOUCH_SWIPE_CS.contains("finally { rawOk = false; rawSettled.Set(); }"));
}

// PORT-NOTE: not in the TypeScript suite: pins the C# and the script around it to the text the original evaluates to.
#[test]
fn the_script_is_the_originals_byte_for_byte() {
    let hash = |text: &str| hex::encode(Sha256::digest(text.as_bytes()));
    assert_eq!(
        hash(TOUCH_SWIPE_CS),
        "1d1e0b6eb5b4c8e8cf709ad24a218cbad3100d9355144302f57b5824cd9db2b1"
    );
    assert_eq!(
        hash(&touch_swipe_script(Some(1234))),
        "b821eedaf37640c785ff3b9850a61bb29631a849aac303fd6e6fbaa38cd2c3c4"
    );
}

// describe('the watcher')

#[tokio::test(start_paused = true)]
async fn runs_only_while_wanted_and_opens_the_overlay_on_a_swipe() {
    let (spawn, procs) = fake_spawn();
    let (w, on_swipe) = watcher_with(Logger::silent(), spawn);
    assert_eq!(procs.lock().len(), 0);
    w.set(true);
    w.set(true);
    assert_eq!(procs.lock().len(), 1);
    let p = nth(&procs, 0);
    assert!(p
        .written
        .lock()
        .contains(&format!("[PlayOutTouchSwipe]::Run({})", std::process::id())));
    p.out("{\"ready\":true,\"touch\":true}\r\nd 40 600 1920 1200 0\r\nm 3");
    p.out("00 600 80\r\n");
    assert_eq!(on_swipe.load(Ordering::SeqCst), 1);
    w.set(false);
    assert!(p.stdin_ended.load(Ordering::SeqCst));
    assert!(!w.running());
    advance(2000).await;
    assert!(p.killed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn logs_info_lines_at_debug_and_opens_the_overlay_once_for_one_finger_seen_by_both_sources() {
    let (spawn, procs) = fake_spawn();
    let (log, lines) = capturing_logger();
    let (w, on_swipe) = watcher_with(log, spawn);
    w.set(true);
    let p = nth(&procs, 0);
    p.out("{\"ready\":true,\"touch\":true}\r\n{\"info\":\"raw touch input registered\"}\r\n");
    assert!(lines.has(Level::DEBUG, "touch watcher: raw touch input registered"));
    p.out(
        "d 30 600 1920 1200 0 m\r\nm 300 600 50\r\nu 60\r\nd 30 600 1920 1200 60 r\r\nm 300 600 80\r\n",
    );
    assert_eq!(on_swipe.load(Ordering::SeqCst), 1);
    assert!(lines.has(
        Level::INFO,
        "swipe from the left (mouse hook): opening the overlay"
    ));
    w.dispose();
}

#[tokio::test(start_paused = true)]
async fn restarts_a_watcher_that_dies_then_gives_up() {
    let (spawn, procs) = fake_spawn();
    let (log, lines) = capturing_logger();
    let (w, _on_swipe) = watcher_with(log, spawn);
    w.set(true);
    for i in 0..3 {
        nth(&procs, i).exit(1);
        advance(60_000).await;
    }
    assert_eq!(procs.lock().len(), 4);
    nth(&procs, 3).exit(1);
    advance(60_000).await;
    assert_eq!(procs.lock().len(), 4);
    assert!(lines.any(Level::ERROR));
    // A new start (the next game) tries again.
    w.set(false);
    w.set(true);
    assert_eq!(procs.lock().len(), 5);
    w.dispose();
}

// PORT-NOTE: not in the TypeScript suite: the warning's text (Node's unsigned exit code, the first line of stderr).
#[tokio::test(start_paused = true)]
async fn warns_with_the_exit_code_and_the_first_line_of_stderr() {
    let (spawn, procs) = fake_spawn();
    let (log, lines) = capturing_logger();
    let (w, _on_swipe) = watcher_with(log, spawn);
    w.set(true);
    let p = nth(&procs, 0);
    (p.sink)(PadProcessEvent::Stderr(
        "\r\nAdd-Type : error\r\nAt line:2\r\n".to_string(),
    ));
    p.exit(-1_073_741_502);
    assert!(lines.has(
        Level::WARN,
        "touch watcher exited (3221225794): Add-Type : error"
    ));
    w.dispose();
}

// PORT-NOTE: not in the TypeScript suite: a line only counts while its process does (see watcher.rs).
#[tokio::test(start_paused = true)]
async fn lines_left_after_a_swipe_switched_the_watcher_off_do_not_count() {
    let (spawn, procs) = fake_spawn();
    let (log, lines) = capturing_logger();
    let slot: Arc<Mutex<Option<TouchSwipeWatcher>>> = Arc::default();
    let to_stop = slot.clone();
    let w = create_touch_swipe_watcher(TouchSwipeDeps {
        log,
        on_swipe: Arc::new(move || {
            let watcher = to_stop.lock().take();
            if let Some(watcher) = watcher {
                watcher.set(false);
            }
        }),
        spawn: Some(spawn),
    });
    *slot.lock() = Some(w.clone());
    w.set(true);
    let p = nth(&procs, 0);
    p.out("d 40 600 1920 1200 0\r\nm 300 600 80\r\n{\"info\":\"too late\"}\r\n");
    assert!(!w.running());
    assert!(p.stdin_ended.load(Ordering::SeqCst));
    assert!(!lines.has(Level::DEBUG, "touch watcher: too late"));
    // Its end is no failure of the run that follows: nothing is restarted, nothing is warned about.
    w.set(true);
    p.exit(1);
    advance(60_000).await;
    assert_eq!(procs.lock().len(), 2);
    assert!(w.running());
    assert!(!lines.any(Level::WARN));
    w.dispose();
}

// PORT-NOTE: not in the TypeScript suite: what this port adds around the process (its own pipes, other threads).
#[tokio::test(start_paused = true)]
async fn a_restart_that_is_waited_for_is_dropped_when_the_watcher_is_switched_off() {
    let (spawn, procs) = fake_spawn();
    let (w, _on_swipe) = watcher_with(Logger::silent(), spawn);
    w.set(true);
    nth(&procs, 0).exit(1);
    assert!(!w.running());
    w.set(false);
    w.set(true);
    assert_eq!(procs.lock().len(), 2);
    advance(60_000).await;
    assert_eq!(procs.lock().len(), 2);
    assert!(w.running());
    w.dispose();
    assert!(!w.running());
}
