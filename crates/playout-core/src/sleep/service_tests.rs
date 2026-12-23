// Port of src/main/sleep/service.test.ts.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::service::{
    create_sleep_wake_service, SleepTimer, SleepTimerFn, SleepWakeDeps, SleepWakeNative,
    SleepWakeService, SETTLE_MS, THAW_SLOW_MS, THAW_TRIES,
};
use crate::logger::create_logger;
use crate::native_host::native_ops::{ForegroundWindow, PauseResult, Rect};
use crate::overlay::pause_owners::{create_pause_owners, PauseProcess};

// --- the log ---------------------------------------------------------------------------------------------------------

type Lines = Arc<Mutex<Vec<(tracing::Level, String)>>>;

/// Keeps what the service logs.
struct LogLines(Lines);

struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl tracing::Subscriber for LogLines {
    fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut message = MessageOf(String::new());
        event.record(&mut message);
        self.0.lock().push((*event.metadata().level(), message.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

/// One test's folder and log.
struct Bed {
    dir: tempfile::TempDir,
    lines: Lines,
    // The test's runtime runs on this thread alone, so the service's lines come here.
    _capture: tracing::subscriber::DefaultGuard,
}

fn bed() -> Bed {
    // Before the capture: it installs the app's own subscriber for the whole program.
    create_logger("sleep");
    let lines = Lines::default();
    Bed {
        dir: tempfile::Builder::new()
            .prefix("playout-sleep-")
            .tempdir()
            .unwrap(),
        _capture: tracing::subscriber::set_default(LogLines(lines.clone())),
        lines,
    }
}

/// Waits for something the service does in its own time. It reads and writes real files behind its timers, which
/// takes as long as the disk and the processor allow: a fixed pause is too short on a busy PC.
async fn until(what: &str, check: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !check() {
        assert!(Instant::now() < end, "never happened: {what}");
        pause_ms(5).await;
    }
}

async fn pause_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

impl Bed {
    fn sleep_file(&self, name: &str) -> PathBuf {
        self.dir.path().join("sleep").join(name)
    }

    fn frozen_file(&self) -> PathBuf {
        self.sleep_file("frozen.json")
    }

    fn ledger_file(&self) -> PathBuf {
        self.sleep_file("wake-sources.json")
    }

    fn put(&self, name: &str, value: Value) {
        std::fs::create_dir_all(self.dir.path().join("sleep")).unwrap();
        std::fs::write(self.sleep_file(name), value.to_string()).unwrap();
    }

    /// A step of the service is over once it has logged its outcome (the last thing each step does).
    async fn logged_times(&self, level: tracing::Level, text: &str, times: usize) {
        until(text, || {
            let lines = self.lines.lock();
            lines
                .iter()
                .filter(|(l, message)| *l == level && message.contains(text))
                .count()
                == times
        })
        .await;
    }

    async fn info(&self, text: &str) {
        self.logged_times(tracing::Level::INFO, text, 1).await;
    }

    async fn warned(&self, text: &str) {
        self.logged_times(tracing::Level::WARN, text, 1).await;
    }
}

async fn gone(file: &Path) {
    until("the file is gone", || !file.exists()).await;
}

fn read_json(file: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

// --- the fakes -------------------------------------------------------------------------------------------------------

const PCSX2: &str = r"C:\Games\pcsx2-qt.exe";

fn game(exe: &str, pid: i64, fullscreen: bool) -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "77".to_string(),
        pid,
        exe: exe.to_string(),
        title: String::new(),
        rect: Rect::default(),
        monitor: None,
        fullscreen,
        exclusive: false,
    }
}

/// Timers run only when the test says so.
#[derive(Clone, Default)]
struct Timers {
    pending: Arc<Mutex<Vec<(u64, SleepTimerFn)>>>,
    next: Arc<Mutex<u64>>,
}

impl Timers {
    fn set(&self, f: SleepTimerFn) -> SleepTimer {
        let id = {
            let mut next = self.next.lock();
            *next += 1;
            *next
        };
        self.pending.lock().push((id, f));
        let pending = self.pending.clone();
        SleepTimer::new(move || pending.lock().retain(|(other, _)| *other != id))
    }

    async fn run(&self) {
        let now = std::mem::take(&mut *self.pending.lock());
        for (_, f) in now {
            f();
        }
        pause_ms(20).await;
    }
}

type PauseCall = (i64, bool, Option<i64>);
type PauseAnswer = Arc<dyn Fn(PauseCall) -> BoxFuture<'static, PauseResult> + Send + Sync>;

fn paused(created: i64) -> PauseResult {
    PauseResult {
        ok: true,
        created: Some(created),
        error: None,
    }
}

fn unanswered() -> PauseResult {
    PauseResult {
        ok: false,
        created: None,
        error: Some("timeout".to_string()),
    }
}

/// `pauseProcess`: answers `ok` (created 99) unless the test says otherwise.
#[derive(Default)]
struct PauseMock {
    calls: Mutex<Vec<PauseCall>>,
    once: Mutex<VecDeque<PauseAnswer>>,
    answer: Mutex<Option<PauseAnswer>>,
}

impl PauseMock {
    fn call(&self, call: PauseCall) -> BoxFuture<'static, PauseResult> {
        self.calls.lock().push(call);
        let once = self.once.lock().pop_front();
        match once.or_else(|| self.answer.lock().clone()) {
            Some(answer) => answer(call),
            None => futures::future::ready(paused(99)).boxed(),
        }
    }

    fn once(&self, answer: PauseAnswer) {
        self.once.lock().push_back(answer);
    }

    fn calls(&self) -> Vec<PauseCall> {
        self.calls.lock().clone()
    }

    fn last(&self) -> Option<PauseCall> {
        self.calls.lock().last().copied()
    }

    /// How often it was asked to pause (or, with false, to resume).
    fn count(&self, pause: bool) -> usize {
        self.calls.lock().iter().filter(|c| c.1 == pause).count()
    }
}

type ElevatedAnswer = Box<dyn FnOnce() -> BoxFuture<'static, Option<i32>> + Send>;

/// `runElevatedScript`: exit code 0 unless the test says otherwise.
#[derive(Default)]
struct ElevatedMock {
    scripts: Mutex<Vec<String>>,
    once: Mutex<VecDeque<ElevatedAnswer>>,
    never: AtomicBool,
}

impl ElevatedMock {
    fn call(&self, script: &str) -> BoxFuture<'static, Option<i32>> {
        self.scripts.lock().push(script.to_string());
        if self.never.load(Ordering::SeqCst) {
            return futures::future::pending().boxed();
        }
        let once = self.once.lock().pop_front();
        match once {
            Some(answer) => answer(),
            None => futures::future::ready(Some(0)).boxed(),
        }
    }

    /// The next run does `run` and exits with its answer.
    fn once(&self, run: impl FnOnce() -> Option<i32> + Send + 'static) {
        self.once
            .lock()
            .push_back(Box::new(move || async move { run() }.boxed()));
    }

    fn count(&self) -> usize {
        self.scripts.lock().len()
    }

    fn script(&self, index: usize) -> String {
        self.scripts.lock()[index].clone()
    }
}

struct FakeState {
    enabled: bool,
    running: bool,
    fg: Option<ForegroundWindow>,
    idle: &'static str,
    images: Option<HashSet<String>>,
}

struct FakeNative {
    state: Arc<Mutex<FakeState>>,
    pause: PauseProcess,
}

#[async_trait]
impl SleepWakeNative for FakeNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        self.state.lock().fg.clone()
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        (self.pause)(pid, pause, created).await
    }
}

struct Setup {
    user_data: PathBuf,
    state: Arc<Mutex<FakeState>>,
    pause: Arc<PauseMock>,
    elevated: Arc<ElevatedMock>,
    t: Timers,
}

fn setup(bed: &Bed) -> Setup {
    Setup {
        user_data: bed.dir.path().to_path_buf(),
        state: Arc::new(Mutex::new(FakeState {
            enabled: true,
            running: true,
            fg: Some(game(PCSX2, 4242, true)),
            idle: "active",
            images: Some(HashSet::new()),
        })),
        pause: Arc::default(),
        elevated: Arc::default(),
        t: Timers::default(),
    }
}

impl Setup {
    fn deps(&self) -> SleepWakeDeps<FakeNative> {
        let state = || self.state.clone();
        SleepWakeDeps {
            log: create_logger("sleep"),
            user_data: self.user_data.clone(),
            enabled: {
                let state = state();
                Arc::new(move || state.lock().enabled)
            },
            game_running: {
                let state = state();
                Arc::new(move || state.lock().running)
            },
            native: FakeNative {
                state: state(),
                pause: {
                    let pause = self.pause.clone();
                    Arc::new(move |pid, p, created| pause.call((pid, p, created)))
                },
            },
            is_play_out_window: Arc::new(|_| false),
            running_images: {
                let state = state();
                Arc::new(move || futures::future::ready(state.lock().images.clone()).boxed())
            },
            idle_state: {
                let state = state();
                Arc::new(move || state.lock().idle.to_string())
            },
            run_elevated_script: {
                let elevated = self.elevated.clone();
                Arc::new(move |script: &str| elevated.call(script))
            },
            own_pid: Some(1),
            set_timer: {
                let t = self.t.clone();
                Some(Arc::new(move |f, _ms| t.set(f)))
            },
        }
    }

    fn service(&self) -> SleepWakeService {
        create_sleep_wake_service(self.deps())
    }

    fn set(&self, change: impl FnOnce(&mut FakeState)) {
        change(&mut self.state.lock());
    }
}

type Images = Option<HashSet<String>>;

/// A process list that arrives when the test sends it.
#[derive(Clone)]
struct SlowImages(Arc<Mutex<futures::future::Shared<BoxFuture<'static, Images>>>>);

fn slow_list() -> (
    oneshot::Sender<Images>,
    futures::future::Shared<BoxFuture<'static, Images>>,
) {
    let (send, receive) = oneshot::channel();
    (
        send,
        async move { receive.await.unwrap_or(None) }
            .boxed()
            .shared(),
    )
}

impl SlowImages {
    fn new() -> (Self, oneshot::Sender<Images>) {
        let (send, list) = slow_list();
        (SlowImages(Arc::new(Mutex::new(list))), send)
    }

    /// The next reads wait for a new list.
    fn renew(&self) -> oneshot::Sender<Images> {
        let (send, list) = slow_list();
        *self.0.lock() = list;
        send
    }

    fn dep(&self) -> Arc<dyn Fn() -> BoxFuture<'static, Images> + Send + Sync> {
        let slow = self.0.clone();
        Arc::new(move || slow.lock().clone().boxed())
    }
}

// --- Enhanced Sleep/Wake: the game -----------------------------------------------------------------------------------

#[tokio::test]
async fn freezes_the_game_on_sleep_and_resumes_it_once_awake_and_unlocked_after_a_settle() {
    let bed = bed();
    let s = setup(&bed);
    let sleep = s.service();
    sleep.on_sleep().await;
    assert_eq!(s.pause.last(), Some((4242, true, None)));
    assert_eq!(read_json(&bed.frozen_file())["pid"], 4242);
    // A second sleep signal (lock, then suspend) does not freeze twice.
    sleep.on_sleep().await;
    assert_eq!(s.pause.calls().len(), 1);

    // Woken but still locked: the game stays frozen until the unlock.
    s.set(|state| state.idle = "locked");
    sleep.on_wake().await;
    s.t.run().await;
    assert_eq!(s.pause.calls().len(), 1);
    s.set(|state| state.idle = "active");
    sleep.on_unlock().await;
    s.t.run().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(99))));
    gone(&bed.frozen_file()).await;
    sleep.dispose().await;
}

#[tokio::test]
async fn freezes_the_game_last_seen_in_front_when_the_lock_screen_is_in_front() {
    let bed = bed();
    let s = setup(&bed);
    let sleep = s.service();
    sleep.start();
    // The watch notes the game in front.
    s.t.run().await;
    // The lock screen is never paused.
    s.set(|state| state.fg = Some(game(r"C:\Windows\System32\LockApp.exe", 9, true)));
    sleep.on_sleep().await;
    assert!(s.pause.calls().contains(&(4242, true, None)));
    sleep.dispose().await;
}

#[tokio::test]
async fn never_freezes_without_a_game_with_the_setting_off_playout_itself_or_under_anti_cheat() {
    let bed = bed();
    let off = setup(&bed);
    off.set(|state| state.enabled = false);
    let none = setup(&bed);
    none.set(|state| state.running = false);
    let shell = setup(&bed);
    shell.set(|state| state.fg = Some(game(r"C:\Windows\explorer.exe", 10, true)));
    let guarded = setup(&bed);
    guarded.set(|state| state.images = Some(HashSet::from(["easyanticheat.exe".to_string()])));
    for s in [off, none, shell, guarded] {
        s.service().on_sleep().await;
        assert_eq!(s.pause.calls(), []);
    }
}

#[tokio::test]
async fn never_takes_a_windowed_program_for_the_game_and_never_freezes_when_the_process_list_is_unknown(
) {
    let bed = bed();
    let chat = setup(&bed);
    chat.set(|state| state.fg = Some(game(r"C:\Apps\Discord.exe", 50, false)));
    chat.service().on_sleep().await;
    let unknown = setup(&bed);
    unknown.set(|state| state.images = None);
    unknown.service().on_sleep().await;
    assert_eq!(chat.pause.calls(), []);
    assert_eq!(unknown.pause.calls(), []);
}

#[tokio::test]
async fn thaws_a_game_whose_freeze_finished_after_the_pc_woke_up() {
    let bed = bed();
    let s = setup(&bed);
    let (finish, slow) = oneshot::channel::<()>();
    let slow = slow.map(|_| ()).boxed().shared();
    s.pause.once(Arc::new(move |_| {
        let slow = slow.clone();
        async move {
            slow.await;
            paused(99)
        }
        .boxed()
    }));
    let sleep = s.service();
    let freezing = sleep.on_sleep();
    pause_ms(10).await;
    // Woken (and unlocked) before the freeze answered.
    sleep.on_wake().await;
    finish.send(()).unwrap();
    freezing.await;
    s.t.run().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(99))));
    sleep.dispose().await;
}

#[tokio::test]
async fn does_not_freeze_once_the_pc_is_awake_again_when_the_checks_before_the_freeze_outlasted_the_sleep(
) {
    let bed = bed();
    let s = setup(&bed);
    let (images, finish) = SlowImages::new();
    let sleep = create_sleep_wake_service(SleepWakeDeps {
        running_images: images.dep(),
        ..s.deps()
    });
    // Suspend: Windows stops PlayOut while the process list is still being read.
    let freezing = sleep.on_sleep();
    pause_ms(10).await;
    // Awake and unlocked before the list arrived: the game must not stall now.
    sleep.on_wake().await;
    finish.send(Some(HashSet::new())).unwrap();
    freezing.await;
    s.t.run().await;
    assert_eq!(s.pause.calls(), []);
    assert!(!bed.frozen_file().exists());

    // Woken to the lock screen instead: the PC is not in use yet, so the freeze still lands, until the unlock.
    let finish = images.renew();
    let again = sleep.on_sleep();
    pause_ms(10).await;
    s.set(|state| state.idle = "locked");
    sleep.on_wake().await;
    finish.send(Some(HashSet::new())).unwrap();
    again.await;
    assert_eq!(s.pause.last(), Some((4242, true, None)));
    s.set(|state| state.idle = "active");
    sleep.on_unlock().await;
    s.t.run().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(99))));
    sleep.dispose().await;
}

#[tokio::test]
async fn never_leaves_the_game_frozen_when_a_second_sleep_signal_waited_behind_a_freeze_that_outlasted_the_sleep(
) {
    let bed = bed();
    let s = setup(&bed);
    let (images, finish) = SlowImages::new();
    let sleep = create_sleep_wake_service(SleepWakeDeps {
        running_images: images.dep(),
        ..s.deps()
    });
    // Lock, then suspend: the second signal waits behind the first one's checks.
    let first = sleep.on_sleep();
    let second = sleep.on_sleep();
    pause_ms(10).await;
    sleep.on_unlock().await;
    finish.send(Some(HashSet::new())).unwrap();
    tokio::join!(first, second);
    s.t.run().await;
    // Either nothing was frozen, or what was frozen runs again.
    assert_eq!(s.pause.count(true), s.pause.count(false));
    assert_eq!(s.pause.calls(), []);
    sleep.dispose().await;
}

#[tokio::test]
async fn keeps_trying_to_resume_a_game_the_native_host_does_not_answer_for_and_keeps_its_record() {
    let bed = bed();
    let s = setup(&bed);
    let delays: Arc<Mutex<Vec<u64>>> = Arc::default();
    let answers = Arc::new(AtomicBool::new(false));
    *s.pause.answer.lock() = Some({
        let answers = answers.clone();
        Arc::new(move |(_, p, _)| {
            let result = if p || answers.load(Ordering::SeqCst) {
                paused(99)
            } else {
                unanswered()
            };
            futures::future::ready(result).boxed()
        })
    });
    let sleep = create_sleep_wake_service(SleepWakeDeps {
        set_timer: Some({
            let (delays, t) = (delays.clone(), s.t.clone());
            Arc::new(move |f, ms| {
                delays.lock().push(ms);
                t.set(f)
            })
        }),
        ..s.deps()
    });
    sleep.on_sleep().await;
    sleep.on_wake().await;
    let tries = THAW_TRIES as usize;
    for _ in 0..tries + 2 {
        s.t.run().await;
    }
    // Not given up after THAW_TRIES: tried on, slowly, and the record is still there.
    assert_eq!(s.pause.count(false), tries + 2);
    assert_eq!(delays.lock()[..tries], vec![SETTLE_MS; tries]);
    assert_eq!(delays.lock()[tries..], [THAW_SLOW_MS; 3]);
    let record = read_json(&bed.frozen_file());
    assert_eq!(record["pid"], 4242);
    assert_eq!(record["created"], 99);
    // Still known as frozen: another sleep never freezes it a second time over it.
    sleep.on_sleep().await;
    assert_eq!(s.pause.count(true), 1);

    // The host answers again: the game runs and the record goes.
    answers.store(true, Ordering::SeqCst);
    sleep.on_wake().await;
    s.t.run().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(99))));
    gone(&bed.frozen_file()).await;
    let settled = s.pause.count(false);
    s.t.run().await;
    assert_eq!(s.pause.count(false), settled);
    sleep.dispose().await;
}

#[tokio::test]
async fn shares_one_suspend_with_the_overlay_pause_whichever_of_the_two_resumes_first() {
    let bed = bed();
    for sleep_first in [true, false] {
        // Windows counts suspends: the game runs only at 0.
        let suspended = Arc::new(AtomicI64::new(0));
        let native: PauseProcess = {
            let suspended = suspended.clone();
            Arc::new(move |_pid, p, _created| {
                let suspended = suspended.clone();
                async move {
                    let now = suspended.load(Ordering::SeqCst) + if p { 1 } else { -1 };
                    suspended.store(now.max(0), Ordering::SeqCst);
                    paused(99)
                }
                .boxed()
            })
        };
        let count = || suspended.load(Ordering::SeqCst);
        let owners = create_pause_owners(native);
        let overlay_pause = owners.owner("overlay");
        let s = setup(&bed);
        let sleep = create_sleep_wake_service(SleepWakeDeps {
            native: FakeNative {
                state: s.state.clone(),
                pause: owners.owner("sleep"),
            },
            ..s.deps()
        });
        // The overlay is open over the paused game when the screen locks.
        overlay_pause(4242, true, None).await;
        sleep.on_sleep().await;
        assert_eq!(count(), 1);
        let unlock = || async {
            sleep.on_unlock().await;
            s.t.run().await;
        };
        if sleep_first {
            unlock().await;
            // Still paused under the open overlay.
            assert_eq!(count(), 1);
            overlay_pause(4242, false, Some(99)).await;
        } else {
            overlay_pause(4242, false, Some(99)).await;
            // Still frozen behind the lock screen.
            assert_eq!(count(), 1);
            unlock().await;
        }
        assert_eq!(count(), 0);
        gone(&bed.frozen_file()).await;
        sleep.dispose().await;
    }
}

#[tokio::test]
async fn keeps_a_freeze_the_native_host_did_not_answer_so_the_wake_still_resumes_it() {
    let bed = bed();
    let s = setup(&bed);
    s.pause
        .once(Arc::new(|_| futures::future::ready(unanswered()).boxed()));
    let sleep = s.service();
    sleep.on_sleep().await;
    sleep.on_wake().await;
    s.t.run().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(0))));
    sleep.dispose().await;
}

#[tokio::test]
async fn resumes_a_game_a_crash_left_frozen_and_on_quit() {
    let bed = bed();
    bed.put(
        "frozen.json",
        json!({ "pid": 7, "created": 5, "program": "Game.exe" }),
    );
    let s = setup(&bed);
    let sleep = s.service();
    sleep.start();
    until("the game is resumed", || {
        s.pause.calls().contains(&(7, false, Some(5)))
    })
    .await;
    sleep.on_sleep().await;
    sleep.dispose().await;
    assert_eq!(s.pause.last(), Some((4242, false, Some(99))));
}

// --- Enhanced Sleep/Wake: the Windows changes ------------------------------------------------------------------------

/// The elevated step wrote `ledger` and exited with `code`.
fn writes(file: PathBuf, ledger: Value, code: Option<i32>) -> impl FnOnce() -> Option<i32> + Send {
    move || {
        std::fs::write(file, ledger.to_string()).unwrap();
        code
    }
}

/// Starts a service and lets its timers run twice (the start-up step among them).
async fn started(s: &Setup) -> SleepWakeService {
    let sleep = s.service();
    sleep.start();
    s.t.run().await;
    s.t.run().await;
    sleep
}

#[tokio::test]
async fn makes_them_once_after_start_up_and_undoes_exactly_what_the_ledger_records_when_turned_off()
{
    let bed = bed();
    let s = setup(&bed);
    s.elevated.once(writes(
        bed.ledger_file(),
        json!({
            "devices": ["Intel(R) Wi-Fi 6E AX211 160MHz"],
            "hibernate": { "scheme": "381b4222-f694-41f0-9685-ff5bb260df2e", "ac": 0, "dc": null }
        }),
        Some(0),
    ));
    let sleep = s.service();
    sleep.start();
    assert_eq!(s.elevated.count(), 0);
    s.t.run().await;
    s.t.run().await;
    bed.info("wake disarmed").await;
    assert_eq!(s.elevated.count(), 1);
    assert!(s
        .elevated
        .script(0)
        .contains("powercfg -devicequery wake_armed"));

    // A restart does not ask again.
    let again = started(&s).await;
    assert_eq!(s.elevated.count(), 1);

    // The undo waits behind the restart's own step: the second prompt being the undo also says that step asked
    // nothing.
    s.set(|state| state.enabled = false);
    again.sync();
    bed.info("Windows changes undone").await;
    assert_eq!(s.elevated.count(), 2);
    let revert = s.elevated.script(1);
    assert!(revert.contains("powercfg -deviceenablewake 'Intel(R) Wi-Fi 6E AX211 160MHz'"));
    assert!(revert.contains("/setacvalueindex"));
    assert!(!revert.contains("/setdcvalueindex"));
    assert!(!bed.ledger_file().exists());
    sleep.dispose().await;
    again.dispose().await;
}

#[tokio::test]
async fn keeps_what_an_earlier_run_changed_when_it_runs_again() {
    let bed = bed();
    let s = setup(&bed);
    bed.put(
        "wake-sources.json",
        json!({
            "devices": ["Old NIC"],
            "hibernate": { "scheme": "381b4222-f694-41f0-9685-ff5bb260df2e", "ac": 0, "dc": 0 }
        }),
    );
    s.elevated.once(writes(
        bed.ledger_file(),
        json!({ "devices": ["New NIC"], "hibernate": null }),
        Some(0),
    ));
    let sleep = started(&s).await;
    bed.info("wake disarmed").await;
    let merged = read_json(&bed.ledger_file());
    assert_eq!(merged["devices"], json!(["Old NIC", "New NIC"]));
    assert_eq!(merged["power"].as_array().unwrap().len(), 1);
    let change = &merged["power"][0];
    assert_eq!(change["setting"], "9d7815a6-7ee4-497e-8888-515a05f02364");
    assert_eq!(change["ac"], 0);
    assert_eq!(change["dc"], 0);
    sleep.dispose().await;
}

#[tokio::test]
async fn never_counts_a_step_that_did_not_run_as_done_and_keeps_the_earlier_ledger_aside_until_it_is_merged(
) {
    let bed = bed();
    let s = setup(&bed);
    bed.put("state.json", json!({ "applied": true, "declined": false }));
    bed.put(
        "wake-sources.json",
        json!({ "devices": ["Old NIC"], "hibernate": null }),
    );
    let prior_file = bed.sleep_file("wake-sources.prior.json");
    let set_aside: Arc<Mutex<Option<Value>>> = Arc::default();
    // Could not start (code None), after the script had already begun a new, empty ledger.
    s.elevated.once({
        let (prior_file, set_aside) = (prior_file.clone(), set_aside.clone());
        let write = writes(
            bed.ledger_file(),
            json!({ "devices": [], "power": [] }),
            None,
        );
        move || {
            *set_aside.lock() = Some(read_json(&prior_file)["devices"].clone());
            write()
        }
    });
    let sleep = started(&s).await;
    bed.warned("the Windows changes failed").await;
    assert_eq!(*set_aside.lock(), Some(json!(["Old NIC"])));
    assert_eq!(read_json(&bed.ledger_file())["devices"], json!(["Old NIC"]));
    assert!(!prior_file.exists());
    // Tried again at the next start.
    let again = started(&s).await;
    bed.info("wake disarmed").await;
    assert_eq!(s.elevated.count(), 2);
    sleep.dispose().await;
    again.dispose().await;
}

#[tokio::test]
async fn makes_the_changes_again_when_turned_back_on_after_an_undo_that_partly_failed() {
    let bed = bed();
    let s = setup(&bed);
    bed.put(
        "state.json",
        json!({ "applied": true, "declined": false, "version": 2 }),
    );
    bed.put(
        "wake-sources.json",
        json!({ "devices": ["NIC"], "hibernation": true }),
    );
    s.set(|state| state.enabled = false);
    let sleep = s.service();
    s.elevated.once(|| Some(2)); // the undo partly failed
    sleep.start();
    bed.warned("could not be undone").await;
    assert!(s.elevated.script(0).contains("powercfg /hibernate off"));
    s.set(|state| state.enabled = true);
    sleep.sync();
    bed.info("wake disarmed").await;
    assert_eq!(s.elevated.count(), 2);
    assert!(s
        .elevated
        .script(1)
        .contains("powercfg -devicequery wake_armed"));
    sleep.dispose().await;
}

#[tokio::test]
async fn keeps_the_start_up_step_when_another_setting_changes_and_never_undoes_while_the_setting_is_on(
) {
    let bed = bed();
    let s = setup(&bed);
    let sleep = s.service();
    sleep.start();
    sleep.sync(); // some other setting changed within the first 20 s
    s.t.run().await;
    s.t.run().await;
    // (The step leaves no record in this test, so it ends as failed and is made again when turned back on.)
    bed.warned("the Windows changes failed").await;
    assert_eq!(s.elevated.count(), 1);
    // Off then on again before the undo ran: no prompt to undo.
    s.set(|state| state.enabled = false);
    sleep.sync();
    s.set(|state| state.enabled = true);
    sleep.sync();
    // Everything the two changes started is over once the step made on turning it back on is.
    bed.logged_times(tracing::Level::WARN, "the Windows changes failed", 2)
        .await;
    assert!(s
        .elevated
        .scripts
        .lock()
        .iter()
        .all(|script| script.contains("wake_armed")));
    sleep.dispose().await;
}

#[tokio::test]
async fn does_not_ask_to_undo_at_every_start_after_the_undo_was_declined() {
    let bed = bed();
    let s = setup(&bed);
    bed.put(
        "state.json",
        json!({ "applied": true, "declined": false, "version": 2 }),
    );
    bed.put("wake-sources.json", json!({ "devices": ["NIC"] }));
    s.set(|state| state.enabled = false);
    s.elevated.once(|| Some(1223));
    let first = s.service();
    first.start();
    bed.info("undoing the Windows changes was declined").await;
    let second = s.service();
    second.start();
    pause_ms(30).await;
    assert_eq!(s.elevated.count(), 1);
    first.dispose().await;
    second.dispose().await;
}

#[tokio::test]
async fn runs_once_more_where_an_older_version_of_the_step_ran_keeping_what_it_changed() {
    let bed = bed();
    let s = setup(&bed);
    bed.put("state.json", json!({ "applied": true, "declined": false }));
    bed.put(
        "wake-sources.json",
        json!({ "devices": ["Old NIC"], "hibernate": null }),
    );
    s.elevated.once(writes(
        bed.ledger_file(),
        json!({
            "devices": [],
            "power": [{
                "scheme": "381b4222-f694-41f0-9685-ff5bb260df2e",
                "sub": "fea3413e-7e05-4911-9a71-700331f1c294",
                "setting": "f15576e8-98b7-4186-b944-eafa664402d9",
                "target": 0,
                "ac": 1,
                "dc": 2
            }],
            "hibernation": false,
            "maintenanceWake": null
        }),
        Some(0),
    ));
    let sleep = started(&s).await;
    bed.info("wake disarmed").await;
    assert_eq!(s.elevated.count(), 1);
    let merged = read_json(&bed.ledger_file());
    assert_eq!(merged["devices"], json!(["Old NIC"]));
    assert_eq!(merged["power"].as_array().unwrap().len(), 1);
    // And not again at the next start.
    let again = started(&s).await;
    assert_eq!(s.elevated.count(), 1);
    sleep.dispose().await;
    again.dispose().await;
}

#[tokio::test]
async fn never_makes_the_game_wait_behind_an_unanswered_elevation_prompt_nor_the_quit() {
    let bed = bed();
    let s = setup(&bed);
    s.elevated.never.store(true, Ordering::SeqCst);
    let sleep = s.service();
    sleep.start();
    s.t.run().await; // the elevated step starts and never ends
    sleep.on_sleep().await;
    assert!(s.pause.calls().contains(&(4242, true, None)));
    let quit = Instant::now();
    sleep.dispose().await;
    assert!(quit.elapsed() < Duration::from_millis(4000));
}

#[tokio::test]
async fn does_not_ask_again_after_a_declined_prompt_until_the_setting_is_turned_on_again() {
    let bed = bed();
    let s = setup(&bed);
    s.elevated.once(|| Some(1223));
    // A service runs its Windows steps one after the other, and the undo starts by reading the setting: the prompts
    // counted at that moment are all that the start-up step before it asked for.
    let turned_off_and_on = Arc::new(AtomicBool::new(false));
    let asked_by_start_up: Arc<Mutex<Option<usize>>> = Arc::default();
    let service = || {
        let (state, elevated) = (s.state.clone(), s.elevated.clone());
        let (turned, asked) = (turned_off_and_on.clone(), asked_by_start_up.clone());
        create_sleep_wake_service(SleepWakeDeps {
            enabled: Arc::new(move || {
                if turned.load(Ordering::SeqCst) {
                    asked.lock().get_or_insert_with(|| elevated.count());
                }
                state.lock().enabled
            }),
            ..s.deps()
        })
    };
    let run_timers = || async {
        s.t.run().await;
        s.t.run().await;
    };
    let sleep = service();
    sleep.start();
    run_timers().await;
    // The refusal is on record (state.json) before the next start reads it.
    bed.info("the Windows changes were declined").await;
    let later = service();
    later.start();
    run_timers().await;
    assert_eq!(s.elevated.count(), 1);
    s.set(|state| state.enabled = false);
    later.sync();
    s.set(|state| state.enabled = true);
    later.sync();
    turned_off_and_on.store(true, Ordering::SeqCst);
    // (The step leaves no record in this test, so it ends as failed.)
    bed.warned("the Windows changes failed").await;
    assert_eq!(*asked_by_start_up.lock(), Some(1));
    assert_eq!(s.elevated.count(), 2);
    sleep.dispose().await;
    later.dispose().await;
}

// --- not in the original ---------------------------------------------------------------------------------------------

/// `on_sleep` answers with a future, but the freeze does not wait for anybody to await it (as the original's promise).
#[tokio::test]
async fn a_sleep_signal_nobody_waits_for_still_freezes_the_game() {
    fn ignore(_: impl Future<Output = ()>) {}
    let bed = bed();
    let s = setup(&bed);
    let sleep = s.service();
    ignore(sleep.on_sleep());
    until("the game is frozen", || {
        s.pause.last() == Some((4242, true, None))
    })
    .await;
    sleep.dispose().await;
}

/// A wake counts from the call, before anybody polls its future: the freeze still being checked must not land.
#[tokio::test]
async fn a_wake_signal_nobody_waits_for_still_stops_a_freeze_under_way() {
    let bed = bed();
    let s = setup(&bed);
    let (images, finish) = SlowImages::new();
    let sleep = create_sleep_wake_service(SleepWakeDeps {
        running_images: images.dep(),
        ..s.deps()
    });
    let freezing = sleep.on_sleep();
    pause_ms(10).await;
    let woken = sleep.on_wake();
    finish.send(Some(HashSet::new())).unwrap();
    freezing.await;
    assert_eq!(s.pause.calls(), []);
    woken.await;
    sleep.dispose().await;
}
