use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::PadInfo;
use playout_shared::types::{Game, Settings, SettingsPatch};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::gate::{GateReason, GateResult, IngameGate};
use super::helper::{
    HelperFailure, IngameHelper, InjectOptions, InjectResult, InjectStep, PeerPartyInviteAnswer,
    ProbeOk, ProbeResult,
};
use super::pipe_server::{PipeServer, PipeServerEvent, PipeServerEvents, PipeServerListener};
use super::protocol::{
    FaultPayload, HelloPayload, PresentingPayload, ResizePayload, ToDll, UnsupportedPayload,
};
use super::session::{
    create_ingame_session, FrameSink, IngameGame, IngamePump, IngameSession, IngameSessionDeps,
    IngameSessionSettings, PrepareSize, TimingPatch, TryOpenOptions,
};
use crate::host::Unsubscribe;
use crate::logger::Logger;
use crate::native_host::native_ops::Rect;
use crate::overlay::overlay_logic::{ForegroundWindow, OverlayTarget};

fn fg() -> ForegroundWindow {
    ForegroundWindow {
        hwnd: "500".to_string(),
        pid: 77,
        exe: "D:\\G\\Spel2.exe".to_string(),
        title: String::new(),
        rect: Rect::default(),
        monitor: None,
        fullscreen: true,
        exclusive: true,
    }
}

fn target() -> OverlayTarget {
    OverlayTarget {
        hwnd: "500".to_string(),
        pid: 77,
        exclusive: true,
        program: "Spel2.exe".to_string(),
    }
}

fn game() -> Game {
    serde_json::from_value(json!({
        "id": "steam:1",
        "source": "steam",
        "externalId": "1",
        "platformId": "windows",
        "title": "Spelunky 2",
        "sortTitle": "spelunky 2",
        "installed": true,
        "installDir": "D:\\G",
        "launch": { "kind": "uri", "uri": "steam://rungameid/1" },
        "tracking": { "mode": "installDir", "installDir": "D:\\G" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": {}
    }))
    .expect("a valid game")
}

fn probe() -> ProbeOk {
    ProbeOk {
        pid: 77,
        arch: "x64".to_string(),
        elevated: false,
        protected: false,
        app_container: false,
        anti_cheat: Vec::new(),
        graphics: vec!["d3d11".to_string()],
        injected: false,
        exe: "D:\\G\\Spel2.exe".to_string(),
        checked: None,
    }
}

fn hello_payload() -> HelloPayload {
    HelloPayload {
        proto: 1,
        dll: "0.1.0".to_string(),
        pid: 77,
        token: "t".to_string(),
        api: "d3d11".to_string(),
        width: 1920,
        height: 1080,
        format: 87,
        exclusive: true,
        hwnd: "500".to_string(),
    }
}

/// `setTimeout(f, ms)`.
fn later(ms: u64, f: impl FnOnce() + Send + 'static) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        f();
    });
}

type OnPipe = Arc<dyn Fn(Arc<FakePipe>) + Send + Sync>;
type OnShow = Arc<dyn Fn(Arc<FakePipe>, bool) + Send + Sync>;

/// What the DLL does when injected / on SHOW / on HIDE.
#[derive(Clone)]
struct Script {
    on_inject: OnPipe,
    on_show: OnShow,
    on_hide: OnPipe,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            on_inject: Arc::new(|pipe: Arc<FakePipe>| {
                later(1, move || {
                    pipe.fire(PipeServerEvents::Hello(hello_payload()))
                })
            }),
            on_show: Arc::new(|pipe: Arc<FakePipe>, hold: bool| {
                later(1, move || {
                    pipe.fire(PipeServerEvents::Presenting(PresentingPayload {
                        held: hold,
                    }))
                })
            }),
            on_hide: Arc::new(|pipe: Arc<FakePipe>| {
                later(1, move || pipe.fire(PipeServerEvents::Hidden))
            }),
        }
    }
}

fn nothing() -> OnPipe {
    Arc::new(|_pipe: Arc<FakePipe>| {})
}

struct FakePipe {
    me: Weak<FakePipe>,
    script: Script,
    sent: Mutex<Vec<(u32, Option<Value>)>>,
    frames: Mutex<Vec<Vec<u8>>>,
    live: AtomicBool,
    closed: AtomicBool,
    hello: Mutex<Option<HelloPayload>>,
    listeners: Mutex<HashMap<PipeServerEvent, Vec<(u64, PipeServerListener)>>>,
    next_listener: AtomicI64,
}

impl FakePipe {
    fn new(script: Script) -> Arc<FakePipe> {
        Arc::new_cyclic(|me| FakePipe {
            me: me.clone(),
            script,
            sent: Mutex::new(Vec::new()),
            frames: Mutex::new(Vec::new()),
            live: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            hello: Mutex::new(None),
            listeners: Mutex::new(HashMap::new()),
            next_listener: AtomicI64::new(1),
        })
    }

    fn fire(&self, payload: PipeServerEvents) {
        match &payload {
            PipeServerEvents::Hello(hello) => {
                *self.hello.lock() = Some(hello.clone());
                self.live.store(true, Ordering::SeqCst);
            }
            PipeServerEvents::Gone { .. } => self.live.store(false, Ordering::SeqCst),
            _ => {}
        }
        let listeners: Vec<PipeServerListener> = self
            .listeners
            .lock()
            .get(&payload.event())
            .map(|list| list.iter().map(|(_, l)| l.clone()).collect())
            .unwrap_or_default();
        for listener in listeners {
            listener(&payload);
        }
    }

    /// The types of the messages sent, in order.
    fn types(&self) -> Vec<u32> {
        self.sent.lock().iter().map(|(t, _)| *t).collect()
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PipeServer for FakePipe {
    fn name(&self) -> String {
        "\\\\.\\pipe\\PlayOut-ingame-x".to_string()
    }

    fn token(&self) -> String {
        "t".repeat(64)
    }

    async fn listen(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn connected(&self) -> bool {
        self.live.load(Ordering::SeqCst)
    }

    fn hello(&self) -> Option<HelloPayload> {
        self.hello.lock().clone()
    }

    fn send(&self, r#type: u32, json: Option<&Value>) -> bool {
        let ok = self.live.load(Ordering::SeqCst);
        if ok {
            self.sent.lock().push((r#type, json.cloned()));
        }
        if let Some(me) = self.me.upgrade() {
            if r#type == ToDll::SHOW {
                let hold = json
                    .and_then(|j| j.get("hold"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                (self.script.on_show)(me, hold);
            } else if r#type == ToDll::HIDE {
                (self.script.on_hide)(me);
            }
        }
        ok
    }

    fn send_frame(&self, message: Vec<u8>) -> bool {
        self.frames.lock().push(message);
        true
    }

    fn on(&self, event: PipeServerEvent, listener: PipeServerListener) -> Unsubscribe {
        let id = self.next_listener.fetch_add(1, Ordering::SeqCst) as u64;
        self.listeners
            .lock()
            .entry(event)
            .or_default()
            .push((id, listener));
        let me = self.me.clone();
        Box::new(move || {
            if let Some(me) = me.upgrade() {
                if let Some(list) = me.listeners.lock().get_mut(&event) {
                    list.retain(|(other, _)| *other != id);
                }
            }
        })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.live.store(false, Ordering::SeqCst);
    }
}

type Pipes = Arc<Mutex<Vec<Arc<FakePipe>>>>;

struct FakeGate {
    result: GateResult,
    checks: AtomicUsize,
}

#[async_trait]
impl IngameGate for FakeGate {
    async fn check(&self, _target: &OverlayTarget, _fg: &ForegroundWindow) -> GateResult {
        self.checks.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }

    fn prewarm(&self, _game_id: &str) {}
}

struct FakeHelper {
    pipes: Pipes,
    script: Script,
    /// `None`: the injector gave no answer.
    answer: Option<InjectResult>,
    injects: Mutex<Vec<InjectOptions>>,
    /// The watch's `resolve`.
    exit: Mutex<Option<oneshot::Sender<Option<i64>>>>,
}

#[async_trait]
impl IngameHelper for FakeHelper {
    async fn available(&self) -> bool {
        true
    }

    fn dll(&self) -> PathBuf {
        PathBuf::from("C:\\x\\PlayOutOverlay64.dll")
    }

    async fn probe(&self, _pid: i64) -> Option<ProbeResult> {
        None
    }

    async fn inject(&self, options: InjectOptions) -> Option<InjectResult> {
        self.injects.lock().push(options);
        if matches!(self.answer, Some(InjectResult::Ok { .. })) {
            let pipe = self.pipes.lock().last().cloned().expect("a pipe");
            (self.script.on_inject)(pipe);
        }
        self.answer.clone()
    }

    async fn watch(&self, _pid: i64) -> Option<i64> {
        let (tx, rx) = oneshot::channel();
        *self.exit.lock() = Some(tx);
        rx.await.ok().flatten()
    }

    async fn peer_party_invite(&self) -> Option<PeerPartyInviteAnswer> {
        None
    }

    fn dispose(&self) {}
}

struct FakePump {
    /// What prepare answers.
    ready: bool,
    prepared: Mutex<Vec<PrepareSize>>,
    shown: Mutex<Vec<Arc<dyn FrameSink>>>,
    hidden: AtomicUsize,
}

#[async_trait]
impl IngamePump for FakePump {
    async fn prepare(&self, size: PrepareSize) -> bool {
        self.prepared.lock().push(size);
        self.ready
    }

    fn show(&self, sink: Arc<dyn FrameSink>) {
        self.shown.lock().push(sink);
    }

    fn hide(&self) {
        self.hidden.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct FakeSettings {
    ingame_never: Mutex<Vec<String>>,
}

impl FakeSettings {
    fn never(&self) -> Vec<String> {
        self.ingame_never.lock().clone()
    }
}

impl IngameSessionSettings for FakeSettings {
    fn get(&self) -> Settings {
        let mut settings = default_settings();
        settings.input.ingame_never = self.never();
        settings
    }

    fn update(&self, patch: SettingsPatch) {
        if let Some(never) = patch.input.and_then(|input| input.ingame_never) {
            *self.ingame_never.lock() = never;
        }
    }
}

#[derive(Default)]
struct Over {
    gate: Option<GateResult>,
    /// `Some(None)`: the injector gives no answer.
    inject: Option<Option<InjectResult>>,
    on_inject: Option<OnPipe>,
    on_show: Option<OnShow>,
    on_hide: Option<OnPipe>,
    pads: Vec<PadInfo>,
    prepare: Option<bool>,
}

struct Setup {
    session: Arc<dyn IngameSession>,
    pipes: Pipes,
    gate: Arc<FakeGate>,
    helper: Arc<FakeHelper>,
    pump: Arc<FakePump>,
    settings: Arc<FakeSettings>,
    notices: Arc<Mutex<Vec<String>>>,
    clock: Arc<AtomicI64>,
    pads: Arc<Mutex<Vec<PadInfo>>>,
}

impl Setup {
    fn pipe(&self, index: usize) -> Arc<FakePipe> {
        self.pipes.lock()[index].clone()
    }

    fn exit(&self, code: Option<i64>) {
        let exit = self.helper.exit.lock().take().expect("a watch");
        let _ = exit.send(code);
    }

    async fn open(&self, hold: bool) -> bool {
        self.session
            .try_open(&target(), &fg(), TryOpenOptions { hold })
            .await
    }

    /// The listener every test uses: the reasons the overlay ended by itself.
    fn ended(&self) -> Arc<Mutex<Vec<String>>> {
        let ended: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = ended.clone();
        let _ = self
            .session
            .on_ended(Arc::new(move |why: &str| seen.lock().push(why.to_string())));
        ended
    }
}

fn setup(over: Over) -> Setup {
    let pipes: Pipes = Arc::new(Mutex::new(Vec::new()));
    let defaults = Script::default();
    let script = Script {
        on_inject: over.on_inject.unwrap_or(defaults.on_inject),
        on_show: over.on_show.unwrap_or(defaults.on_show),
        on_hide: over.on_hide.unwrap_or(defaults.on_hide),
    };
    let settings = Arc::new(FakeSettings::default());
    let notices: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let pads = Arc::new(Mutex::new(over.pads));
    let pump = Arc::new(FakePump {
        ready: over.prepare.unwrap_or(true),
        prepared: Mutex::new(Vec::new()),
        shown: Mutex::new(Vec::new()),
        hidden: AtomicUsize::new(0),
    });
    let gate = Arc::new(FakeGate {
        result: over.gate.unwrap_or_else(|| GateResult::Ok {
            game: game(),
            probe: probe(),
        }),
        checks: AtomicUsize::new(0),
    });
    let helper = Arc::new(FakeHelper {
        pipes: pipes.clone(),
        script: script.clone(),
        answer: over.inject.unwrap_or(Some(InjectResult::Ok {
            pid: 77,
            step: InjectStep::Done,
        })),
        injects: Mutex::new(Vec::new()),
        exit: Mutex::new(None),
    });
    let deps = IngameSessionDeps {
        log: Logger::silent(),
        gate: gate.clone(),
        helper: helper.clone(),
        create_pipe: {
            let pipes = pipes.clone();
            Arc::new(move |_game_pid: i64| {
                let pipe = FakePipe::new(script.clone());
                pipes.lock().push(pipe.clone());
                pipe as Arc<dyn PipeServer>
            })
        },
        pump: pump.clone(),
        pads: {
            let pads = pads.clone();
            Arc::new(move || pads.lock().clone())
        },
        settings: settings.clone(),
        notify: {
            let notices = notices.clone();
            Arc::new(move |_game: &IngameGame, message: &str| {
                notices.lock().push(message.to_string())
            })
        },
        own_pid: Some(999),
        now: Some({
            let clock = clock.clone();
            Arc::new(move || clock.load(Ordering::SeqCst))
        }),
        sleep: None,
        timing: Some(TimingPatch {
            hello_ms: Some(50),
            resize_ms: Some(50),
            presenting_ms: Some(50),
            hidden_ms: Some(50),
            release_max_ms: Some(100),
            release_poll_ms: Some(5),
            crash_window_ms: None,
        }),
    };
    Setup {
        session: create_ingame_session(deps),
        pipes,
        gate,
        helper,
        pump,
        settings,
        notices,
        clock,
        pads,
    }
}

fn pad(buttons: u32) -> PadInfo {
    PadInfo {
        id: "p".to_string(),
        name: "Pad".to_string(),
        buttons,
        axes: None,
        triggers: None,
    }
}

async fn flush() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

fn resize(width: i64, height: i64, format: i64, exclusive: bool) -> PipeServerEvents {
    PipeServerEvents::Resize(ResizePayload {
        width,
        height,
        format,
        exclusive,
    })
}

/// HELLO a millisecond after the injection, as the default script, with this payload.
fn hello_with(payload: HelloPayload) -> OnPipe {
    Arc::new(move |pipe: Arc<FakePipe>| {
        let payload = payload.clone();
        later(1, move || pipe.fire(PipeServerEvents::Hello(payload)));
    })
}

#[tokio::test(start_paused = true)]
async fn injects_waits_for_hello_sizes_the_page_shows_and_waits_for_the_first_present() {
    let s = setup(Over::default());
    assert!(s.open(true).await);
    assert_eq!(
        *s.helper.injects.lock(),
        vec![InjectOptions {
            pid: 77,
            dll: PathBuf::from("C:\\x\\PlayOutOverlay64.dll"),
            pipe: s.pipe(0).name(),
            token: s.pipe(0).token(),
            playout_pid: 999,
        }]
    );
    assert_eq!(
        *s.pump.prepared.lock(),
        vec![PrepareSize {
            width: 1920,
            height: 1080
        }]
    );
    assert_eq!(s.pump.shown.lock().len(), 1);
    assert_eq!(
        s.pipe(0).sent.lock()[0],
        (ToDll::SHOW, Some(json!({ "hold": true })))
    );
    assert!(s.session.active());
    assert_eq!(s.session.active_pid(), Some(77));

    // Frames from the pump go down the pipe.
    let sink = s.pump.shown.lock()[0].clone();
    assert!(sink.send_frame(vec![1]));
    assert_eq!(s.pipe(0).frames.lock().len(), 1);

    s.session.close().await;
    assert!(!s.session.active());
    assert!(s.pump.hidden.load(Ordering::SeqCst) > 0);
    s.session.idle().await;
    assert_eq!(
        s.pipe(0).types(),
        vec![ToDll::SHOW, ToDll::HIDE, ToDll::INPUT_RELEASE]
    );

    // The next open reuses the connection: no second injection.
    assert!(s.open(false).await);
    assert_eq!(s.helper.injects.lock().len(), 1);
    assert_eq!(s.pipes.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn gives_the_controller_back_only_once_every_button_is_up_at_most_release_max_ms() {
    let s = setup(Over {
        pads: vec![pad(4)],
        ..Over::default()
    });
    s.open(false).await;
    s.session.close().await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(!s.pipe(0).types().contains(&ToDll::INPUT_RELEASE));
    *s.pads.lock() = vec![pad(0)];
    s.session.idle().await;
    assert_eq!(s.pipe(0).types().last(), Some(&ToDll::INPUT_RELEASE));

    // A button held for good: released after releaseMaxMs anyway.
    let held = setup(Over {
        pads: vec![pad(1)],
        ..Over::default()
    });
    held.open(false).await;
    held.session.close().await;
    held.session.idle().await;
    assert_eq!(held.pipe(0).types().last(), Some(&ToDll::INPUT_RELEASE));
}

#[tokio::test(start_paused = true)]
async fn an_open_during_a_pending_release_drops_the_release_show_blocks_the_controller_again() {
    let s = setup(Over {
        pads: vec![pad(4)],
        ..Over::default()
    });
    s.open(false).await;
    s.session.close().await;
    assert!(s.open(false).await);
    s.pads.lock().clear();
    s.session.idle().await;
    assert_eq!(
        s.pipe(0).types(),
        vec![ToDll::SHOW, ToDll::HIDE, ToDll::SHOW]
    );
}

#[tokio::test(start_paused = true)]
async fn says_no_without_injecting_when_the_gate_blocks() {
    let s = setup(Over {
        gate: Some(GateResult::Blocked {
            reason: GateReason::VacUnknown,
            detail: None,
        }),
        ..Over::default()
    });
    assert!(!s.open(true).await);
    assert!(s.helper.injects.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fails_on_a_refused_injection_no_hello_or_an_undrawable_back_buffer_two_failures_skip_the_process(
) {
    let refused = setup(Over {
        inject: Some(Some(InjectResult::Failed(HelperFailure {
            pid: 77,
            error: "no".to_string(),
            step: "check".to_string(),
        }))),
        ..Over::default()
    });
    assert!(!refused.open(false).await);
    assert!(!refused.open(false).await);
    assert!(!refused.open(false).await);
    // The third press does not even ask the gate.
    assert_eq!(refused.gate.checks.load(Ordering::SeqCst), 2);

    let silent = setup(Over {
        on_inject: Some(nothing()),
        ..Over::default()
    });
    assert!(!silent.open(false).await);

    let hdr = setup(Over {
        on_inject: Some(hello_with(HelloPayload {
            format: 10,
            ..hello_payload()
        })),
        ..Over::default()
    });
    assert!(!hdr.open(false).await);
    assert!(hdr.pump.shown.lock().is_empty());

    let windowed = setup(Over {
        on_inject: Some(hello_with(HelloPayload {
            exclusive: false,
            ..hello_payload()
        })),
        ..Over::default()
    });
    assert!(!windowed.open(false).await);
}

#[tokio::test(start_paused = true)]
async fn waits_for_the_first_resize_when_hello_has_no_back_buffer_yet() {
    let s = setup(Over {
        on_inject: Some(Arc::new(|pipe: Arc<FakePipe>| {
            let first = pipe.clone();
            later(1, move || {
                first.fire(PipeServerEvents::Hello(HelloPayload {
                    width: 0,
                    height: 0,
                    format: 0,
                    ..hello_payload()
                }))
            });
            later(10, move || pipe.fire(resize(2560, 1440, 28, true)));
        })),
        ..Over::default()
    });
    assert!(s.open(false).await);
    assert_eq!(
        *s.pump.prepared.lock(),
        vec![PrepareSize {
            width: 2560,
            height: 1440
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn backs_out_hide_input_released_when_the_game_draws_no_frame_or_answers_unsupported() {
    let none = setup(Over {
        on_show: Some(Arc::new(|_pipe: Arc<FakePipe>, _hold: bool| {})),
        ..Over::default()
    });
    assert!(!none.open(true).await);
    assert!(!none.session.active());
    assert_eq!(
        none.pipe(0).types(),
        vec![ToDll::SHOW, ToDll::HIDE, ToDll::INPUT_RELEASE]
    );
    assert!(none.pump.hidden.load(Ordering::SeqCst) > 0);

    let unsupported = setup(Over {
        on_show: Some(Arc::new(|pipe: Arc<FakePipe>, _hold: bool| {
            later(1, move || {
                pipe.fire(PipeServerEvents::Unsupported(UnsupportedPayload {
                    reason: "device".to_string(),
                }))
            })
        })),
        ..Over::default()
    });
    // The open itself fails (the window overlay is used then): no 'ended', which would close that fallback.
    let ended = unsupported.ended();
    assert!(!unsupported.open(false).await);
    assert_eq!(
        unsupported.pipe(0).types().last(),
        Some(&ToDll::INPUT_RELEASE)
    );
    assert!(ended.lock().is_empty());

    let gone = setup(Over {
        on_show: Some(Arc::new(|pipe: Arc<FakePipe>, _hold: bool| {
            later(1, move || {
                pipe.fire(PipeServerEvents::Gone {
                    reason: "pipe closed".to_string(),
                })
            })
        })),
        ..Over::default()
    });
    let gone_ended = gone.ended();
    assert!(!gone.open(false).await);
    assert!(gone_ended.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn fails_when_the_page_cannot_be_prepared() {
    let s = setup(Over {
        prepare: Some(false),
        ..Over::default()
    });
    assert!(!s.open(false).await);
    assert!(s.pump.shown.lock().is_empty());
}

#[tokio::test(start_paused = true)]
async fn ends_by_itself_when_the_dll_goes_away_or_the_game_leaves_exclusive_mode() {
    let s = setup(Over::default());
    let ended = s.ended();
    s.open(false).await;
    s.pipe(0).fire(resize(1280, 720, 87, true));
    flush().await;
    assert_eq!(
        s.pump.prepared.lock().last(),
        Some(&PrepareSize {
            width: 1280,
            height: 720
        })
    );
    assert!(s.session.active());
    s.pipe(0).fire(resize(1280, 720, 87, false));
    assert!(!s.session.active());
    assert_eq!(ended.lock().len(), 1);
    // Not exclusive any more: the window overlay is used (it no longer makes the game minimize).
    assert!(!s.open(false).await);

    s.pipe(0).fire(resize(1280, 720, 87, true));
    assert!(s.open(false).await);
    s.pipe(0).fire(PipeServerEvents::Gone {
        reason: "no PONG".to_string(),
    });
    assert!(!s.session.active());
    assert_eq!(ended.lock().len(), 2);
    // The next open injects again on a new pipe (the DLL picks up the new mapping).
    assert!(s.open(false).await);
    assert_eq!(s.pipes.lock().len(), 2);
    assert_eq!(s.helper.injects.lock().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn turns_itself_off_for_a_game_whose_hook_faults_and_tells_the_user() {
    let s = setup(Over::default());
    let ended = s.ended();
    s.open(true).await;
    s.pipe(0).fire(PipeServerEvents::Fault(FaultPayload {
        r#where: "present".to_string(),
        code: 3_221_225_477,
    }));
    assert_eq!(s.settings.never(), vec!["steam:1".to_string()]);
    assert!(s.notices.lock()[0].contains("Spelunky 2"));
    assert!(!s.session.active());
    assert_eq!(ended.lock().len(), 1);
    assert!(s.pipe(0).closed());
    assert!(!s.open(true).await);
}

#[tokio::test(start_paused = true)]
async fn turns_itself_off_for_a_game_that_crashes_within_10_minutes_of_the_injection() {
    let s = setup(Over::default());
    s.open(false).await;
    s.clock.fetch_add(60_000, Ordering::SeqCst);
    s.exit(Some(0xc000_0005));
    flush().await;
    assert_eq!(s.settings.never(), vec!["steam:1".to_string()]);
    assert!(s.notices.lock()[0].contains("crashed (0xC0000005)"));
    assert!(!s.session.active());
}

#[tokio::test(start_paused = true)]
async fn leaves_a_game_alone_that_exits_normally_or_crashes_long_after() {
    let ok = setup(Over::default());
    ok.open(false).await;
    ok.exit(Some(0));
    flush().await;
    assert!(ok.settings.never().is_empty());
    assert!(!ok.session.active());

    let late = setup(Over::default());
    late.open(false).await;
    late.clock.fetch_add(11 * 60_000, Ordering::SeqCst);
    late.exit(Some(0xc000_0005));
    flush().await;
    assert!(late.settings.never().is_empty());
}

/// Not in the TS tests: the watch that could not run drops the connection from the list, but its pipe still reports.
#[tokio::test(start_paused = true)]
async fn still_hears_a_fault_after_the_process_watch_could_not_run() {
    let s = setup(Over::default());
    s.open(false).await;
    s.exit(None);
    flush().await;
    // The pipe is still there, so the game is not taken for gone.
    assert!(s.session.active());
    s.session.close().await;
    s.session.idle().await;
    s.pipe(0).fire(PipeServerEvents::Fault(FaultPayload {
        r#where: "present".to_string(),
        code: 3_221_225_477,
    }));
    assert_eq!(s.settings.never(), vec!["steam:1".to_string()]);
    assert!(s.pipe(0).closed());
}

#[tokio::test(start_paused = true)]
async fn detaches_from_every_game_on_dispose() {
    let s = setup(Over::default());
    s.open(false).await;
    s.session.dispose();
    assert!(s.pipe(0).closed());
    assert!(!s.session.active());
    assert!(!s.open(false).await);
}
