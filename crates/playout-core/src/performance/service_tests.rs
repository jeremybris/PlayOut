use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::{Mutex, MutexGuard};
use playout_shared::api::{ApplyPowerProfileChoice, ApplyPowerProfileOptions, Unsubscribe};
use playout_shared::defaults::default_settings;
use playout_shared::memory::MemorySystemTier;
use playout_shared::overlay::{
    DynamicTdpStatusState, PerformanceStatus, PowerChoice, PowerProfileConfig, PowerProfileId,
    WattsBackendStatusState, WindowsPowerMode,
};
use playout_shared::overlay_extras::BoostPresetId;
use playout_shared::types::{
    Game, GameUserPatch, LaunchResult, PerformanceSettings, PerformanceSettingsDefaultProfile,
    PlayOutEvent, PlayOutEventName, SessionEndedPayload, SessionStartedPayload, Settings,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

use super::asus::AsusProbe;
use super::helper::protocol::{
    parse_info, parse_mem_steps, parse_response, FpsReading, HelperInfo, HelperMemoryResult,
    HelperRequest, HelperResponse, MemoryTrimOptions, RtssLimitResult,
};
use super::helper_client::{
    HelperClient, HelperClientFeature, HelperSetResult, RtssRestoreResult, RtssSelfResult,
};
use super::install::{HelperInstallState, HelperModule, InstallResult};
use super::native::{CpuInfo, NativeRead, OverlayApi, OverlaySource, OverlayValues, PerfNative};
use super::powercfg::{CpuPowerValues, PERFBOOSTMODE};
use super::service::{
    create_performance_service, profile_config, IntervalHandle, PerformanceIo, PerformanceService,
    PerformanceServiceDeps, PerformanceSettingsStore, FPS_RESTART_BACKOFF_MS, HELPER_LOSS_READS,
    HELPER_RECHECK_MAX_EVERY, HELPER_RECHECK_MS, HELPER_START_MS, RTSS_HELPER_RECHECK_MS,
    WATTS_REAPPLY_MS,
};
use super::smu::{CpuId, CpuVendor};
use crate::events::EventBus;
use crate::launcher::types::{
    ChildProcess, GameProcess, LaunchOptions, LauncherService, RunningGame, TrackOptions,
};
use crate::logger::{create_logger, Logger};
use crate::overlay::suite::OverlaySuiteLibrary;
use crate::system::power::{CommandResult, CommandRunner};

const SID: &str = "S-1-5-21-1-2-3-1001";
const PLAN: &str = "381b4222-f694-41f0-9685-ff5bb260df2e";
const NONE: ApplyPowerProfileChoice = ApplyPowerProfileChoice::None;
/// Dynamic TDP's tick, ms (DYNAMIC_TICK_MS).
const TICK_MS: u64 = 1_000;

fn mode_guid(mode: WindowsPowerMode) -> &'static str {
    match mode {
        WindowsPowerMode::Efficiency => "961cc777-2547-4f9d-8174-7d86181b8a7a",
        WindowsPowerMode::Balanced => "00000000-0000-0000-0000-000000000000",
        WindowsPowerMode::Performance => "ded574b5-45a0-4f42-8737-46345c09c238",
    }
}

const MODES: [WindowsPowerMode; 3] = [
    WindowsPowerMode::Efficiency,
    WindowsPowerMode::Balanced,
    WindowsPowerMode::Performance,
];

struct World {
    mode: WindowsPowerMode,
    cpu: CpuPowerValues,
    caption: String,
    asus: Option<AsusProbe>,
    atk: Vec<(u32, i64)>,
    powercfg: Vec<Vec<String>>,
    helper: HelperInstallState,
    helper_calls: Vec<String>,
    /// `Partial<HelperInfo>`, as the helper's JSON.
    helper_info: Map<String, Value>,
    installs: Vec<(HelperModule, String)>,
    removes: u32,
    timers: BTreeMap<u64, Arc<dyn Fn() + Send + Sync>>,
    /// Each timer's interval, ms.
    intervals: BTreeMap<u64, u64>,
    next_timer: u64,
    /// The next N native reads time out.
    fail_reads: u32,
    /// Dynamic TDP: the clock, the sustained watts in force, the frame rate at those watts, the game's processes.
    now: i64,
    watts: Option<f64>,
    fps: fn(Option<f64>) -> Option<f64>,
    pids: Vec<u32>,
    /// The helper's PresentMon: still running after a reading; the next N fpsStart and set calls fail.
    fps_running: bool,
    fps_start_fails: u32,
    set_fails: u32,
    /// The helper's next N info (status) reads time out.
    info_fails: u32,
    /// The helper's next N restore calls fail.
    restore_fails: u32,
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn make_world() -> World {
    World {
        mode: WindowsPowerMode::Balanced,
        cpu: CpuPowerValues {
            max_ac: 100,
            max_dc: 100,
            boost_ac: 2,
            boost_dc: 2,
        },
        caption: "Intel64 Family 6 Model 204 Stepping 2".to_string(),
        asus: None,
        atk: Vec::new(),
        powercfg: Vec::new(),
        helper: HelperInstallState::Installed,
        helper_calls: Vec::new(),
        helper_info: object(json!({
            "method": "intel-msr",
            "cpu": "Test Intel",
            "minWatts": 5,
            "maxWatts": 45,
            "currentWatts": 9
        })),
        installs: Vec::new(),
        removes: 0,
        timers: BTreeMap::new(),
        intervals: BTreeMap::new(),
        next_timer: 1,
        fail_reads: 0,
        now: 1_000_000,
        watts: None,
        fps: |w| w.map(|w| w * 4.0),
        pids: vec![4242, 4343],
        fps_running: true,
        fps_start_fails: 0,
        set_fails: 0,
        info_fails: 0,
        restore_fails: 0,
    }
}

type SharedWorld = Arc<Mutex<World>>;

/// `${n}` of a `number | null`.
fn num(n: Option<f64>) -> String {
    match n {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn join<T: ToString>(list: &[T]) -> String {
    list.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

struct FakeClient {
    w: SharedWorld,
}

#[async_trait]
impl HelperClient for FakeClient {
    fn supports(&self, _feature: HelperClientFeature) -> bool {
        true
    }

    async fn wait_until_running(&self, ms: u64) -> anyhow::Result<()> {
        self.w.lock().helper_calls.push(format!("wait {ms}"));
        Ok(())
    }

    async fn request(&self, _req: HelperRequest) -> anyhow::Result<HelperResponse> {
        Err(anyhow::anyhow!("unused"))
    }

    async fn info(&self) -> anyhow::Result<HelperInfo> {
        let answer = {
            let mut w = self.w.lock();
            w.helper_calls.push("info".to_string());
            if w.info_fails > 0 {
                w.info_fails -= 1;
                anyhow::bail!("the helper did not answer in time");
            }
            let mut answer = object(json!({ "ok": true, "method": null, "cpu": "", "version": 1 }));
            for (key, value) in &w.helper_info {
                answer.insert(key.clone(), value.clone());
            }
            Value::Object(answer)
        };
        parse_info(&parse_response(&answer.to_string())?)
    }

    async fn set(
        &self,
        watts: Option<f64>,
        boost_watts: Option<f64>,
    ) -> anyhow::Result<HelperSetResult> {
        let mut w = self.w.lock();
        w.helper_calls
            .push(format!("set {} {}", num(watts), num(boost_watts)));
        if w.set_fails > 0 {
            w.set_fails -= 1;
            anyhow::bail!("the helper did not answer");
        }
        w.watts = watts;
        Ok(HelperSetResult { watts, boost_watts })
    }

    async fn restore(&self) -> anyhow::Result<()> {
        let mut w = self.w.lock();
        w.helper_calls.push("restore".to_string());
        if w.restore_fails > 0 {
            w.restore_fails -= 1;
            anyhow::bail!("the helper did not answer");
        }
        w.watts = None;
        Ok(())
    }

    async fn fps_start(&self, pids: &[i64]) -> anyhow::Result<()> {
        let mut w = self.w.lock();
        w.helper_calls.push(format!("fpsStart {}", join(pids)));
        if w.fps_start_fails > 0 {
            w.fps_start_fails -= 1;
            anyhow::bail!("PresentMon is missing; reinstall the power helper.");
        }
        Ok(())
    }

    async fn fps(&self) -> anyhow::Result<FpsReading> {
        let mut w = self.w.lock();
        w.helper_calls.push("fps".to_string());
        let fps = (w.fps)(w.watts);
        if !w.fps_running {
            return Ok(FpsReading {
                fps: None,
                frame_time_ms: None,
                pid: None,
                frames: None,
                running: false,
            });
        }
        Ok(FpsReading {
            fps,
            frame_time_ms: fps.filter(|fps| *fps != 0.0).map(|fps| 1000.0 / fps),
            pid: Some(4242),
            frames: None,
            running: true,
        })
    }

    async fn fps_stop(&self) -> anyhow::Result<()> {
        self.w.lock().helper_calls.push("fpsStop".to_string());
        Ok(())
    }

    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult> {
        self.w
            .lock()
            .helper_calls
            .push(format!("rtssLimit {exe} {fps}"));
        Ok(RtssLimitResult {
            exe: exe.to_string(),
            fps,
            created: true,
        })
    }

    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult> {
        self.w.lock().helper_calls.push(format!("rtssSelf {exe}"));
        Ok(RtssSelfResult { changed: true })
    }

    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult> {
        self.w.lock().helper_calls.push("rtssRestore".to_string());
        Ok(RtssRestoreResult { restored: 1 })
    }

    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        _timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        self.w.lock().helper_calls.push(format!(
            "memoryTrim {} {} {}",
            join(pids),
            options.shell,
            options.purge_below_mb
        ));
        Ok(parse_mem_steps(&json!({
            "counts": { "trimmed": pids.len(), "denied": 0, "skipped": 0, "gone": 0 },
            "steps": { "workingSets": { "state": "done" } }
        })))
    }

    fn close(&self) {
        self.w.lock().helper_calls.push("close".to_string());
    }
}

struct FakeNative {
    w: SharedWorld,
}

#[async_trait]
impl PerfNative for FakeNative {
    async fn read(&self) -> anyhow::Result<NativeRead> {
        let mut w = self.w.lock();
        if w.fail_reads > 0 {
            w.fail_reads -= 1;
            anyhow::bail!("timed out");
        }
        let g = mode_guid(w.mode).to_string();
        Ok(NativeRead {
            asus: w.asus,
            scheme: Some(PLAN.to_string()),
            cpu: Some(w.cpu),
            overlay: Some(OverlayValues {
                ac: Some(g.clone()),
                dc: Some(g),
            }),
        })
    }

    async fn active_scheme(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(PLAN.to_string()))
    }

    async fn overlay_api(&self) -> anyhow::Result<OverlayApi> {
        Ok(OverlayApi {
            api: true,
            on_battery: false,
        })
    }

    async fn set_overlay(&self, _source: OverlaySource, guid: &str) -> anyhow::Result<()> {
        let Some(mode) = MODES.into_iter().find(|m| mode_guid(*m) == guid) else {
            anyhow::bail!("unknown overlay {guid}");
        };
        self.w.lock().mode = mode;
        Ok(())
    }

    async fn cpu(&self) -> anyhow::Result<Option<CpuInfo>> {
        let caption = self.w.lock().caption.clone();
        let m = Regex::new(r"Family (\d+) Model (\d+)")
            .expect("valid regex")
            .captures(&caption)
            .expect("a caption with a family and a model");
        Ok(Some(CpuInfo {
            name: "Test CPU".to_string(),
            id: Some(CpuId {
                vendor: if caption.starts_with("AMD") {
                    CpuVendor::Amd
                } else {
                    CpuVendor::Intel
                },
                family: m[1].parse().expect("a family"),
                model: m[2].parse().expect("a model"),
            }),
        }))
    }

    async fn atk_set(&self, devid: u32, value: i64) -> anyhow::Result<i64> {
        self.w.lock().atk.push((devid, value));
        Ok(1)
    }
}

fn fake_io(world: &SharedWorld) -> PerformanceIo {
    let client: Arc<dyn HelperClient> = Arc::new(FakeClient { w: world.clone() });
    let run: CommandRunner = {
        let w = world.clone();
        Arc::new(
            move |_file: &str,
                  args: &[String],
                  _timeout_ms: u64|
                  -> BoxFuture<'static, CommandResult> {
                w.lock().powercfg.push(args.to_vec());
                Box::pin(async {
                    CommandResult {
                        code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                })
            },
        )
    };
    let (state_w, install_w, remove_w, set_w, clear_w, now_w) = (
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
    );
    PerformanceIo {
        native: Arc::new(FakeNative { w: world.clone() }),
        run,
        user_sid: Arc::new(|| async { Ok(SID.to_string()) }.boxed()),
        helper_state: Arc::new(move |_module| {
            let state = state_w.lock().helper;
            async move { Ok(state) }.boxed()
        }),
        helper_client: Arc::new(move |_sid| Ok(client.clone())),
        install: Arc::new(move |module, sid| {
            let mut w = install_w.lock();
            w.installs.push((module, sid));
            w.helper = HelperInstallState::Installed;
            async { Ok(InstallResult::Ok) }.boxed()
        }),
        remove: Arc::new(move || {
            let mut w = remove_w.lock();
            w.removes += 1;
            w.helper = HelperInstallState::Missing;
            async { Ok(InstallResult::Ok) }.boxed()
        }),
        set_interval: Arc::new(move |f, ms| {
            let mut w = set_w.lock();
            let id = w.next_timer;
            w.next_timer += 1;
            w.timers.insert(id, f);
            w.intervals.insert(id, ms);
            let handle: IntervalHandle = Arc::new(id);
            handle
        }),
        clear_interval: Arc::new(move |handle| {
            if let Some(id) = handle.downcast_ref::<u64>() {
                let mut w = clear_w.lock();
                w.timers.remove(id);
                w.intervals.remove(id);
            }
        }),
        now: Some(Arc::new(move || now_w.lock().now)),
        dispose: None,
    }
}

// --- the log, for the tests that read it -----------------------------------------------------------------------

type Lines = Arc<Mutex<Vec<(tracing::Level, String)>>>;

struct LogCapture {
    lines: Lines,
    _guard: tracing::subscriber::DefaultGuard,
}

impl LogCapture {
    fn at(&self, level: tracing::Level) -> Vec<String> {
        self.lines
            .lock()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, text)| text.clone())
            .collect()
    }
}

struct CaptureSubscriber {
    lines: Lines,
}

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
        self.lines
            .lock()
            .push((*event.metadata().level(), visitor.0));
    }

    fn enter(&self, _span: &tracing::span::Id) {}

    fn exit(&self, _span: &tracing::span::Id) {}
}

// --- settings, library, launcher -------------------------------------------------------------------------------

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

struct FakeSettings {
    settings: Mutex<Settings>,
    listeners: Arc<Mutex<Vec<(u64, SettingsListener)>>>,
    next: Mutex<u64>,
}

impl PerformanceSettingsStore for FakeSettings {
    fn get(&self) -> Settings {
        self.settings.lock().clone()
    }

    fn on_change(&self, listener: SettingsListener) -> Unsubscribe {
        let id = {
            let mut next = self.next.lock();
            *next += 1;
            *next
        };
        self.listeners.lock().push((id, listener));
        let listeners = self.listeners.clone();
        Box::new(move || listeners.lock().retain(|(other, _)| *other != id))
    }
}

struct FakeLibrary {
    games: Arc<Mutex<HashMap<String, Game>>>,
    updates: Arc<Mutex<Vec<(String, GameUserPatch)>>>,
}

impl OverlaySuiteLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        self.games.lock().get(id).cloned()
    }

    fn update_game(&self, id: &str, patch: GameUserPatch) -> anyhow::Result<()> {
        self.updates.lock().push((id.to_string(), patch.clone()));
        if let Some(g) = self.games.lock().get_mut(id) {
            let p = patch.user.and_then(|user| user.performance).flatten();
            g.user.performance = p;
        }
        Ok(())
    }
}

struct FakeLauncher {
    w: SharedWorld,
    running: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, _game: &Game, _options: Option<LaunchOptions>) -> LaunchResult {
        panic!("unused")
    }

    fn running(&self) -> Option<RunningGame> {
        self.running.lock().clone().map(|game_id| RunningGame {
            game_id,
            ..RunningGame::default()
        })
    }

    fn track(&self, _game: &Game, _child: ChildProcess, _options: Option<TrackOptions>) {}

    async fn stop(&self, _game_id: &str) -> bool {
        true
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        if self.running.lock().is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .w
            .lock()
            .pids
            .iter()
            .map(|pid| GameProcess {
                pid: *pid,
                name: "game.exe".to_string(),
            })
            .collect())
    }

    fn dispose(&self) {}
}

fn game(id: &str, profile: Option<PowerProfileId>) -> Game {
    game_with(
        id,
        match profile {
            Some(profile) => json!({ "performance": { "profile": profile.as_str() } }),
            None => json!({}),
        },
    )
}

fn game_with(id: &str, user: Value) -> Game {
    serde_json::from_value(json!({
        "id": id,
        "source": "manual",
        "externalId": id,
        "platformId": "pc",
        "title": id,
        "sortTitle": id,
        "installed": true,
        "launch": { "kind": "uri", "uri": "playout-test://game" },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "done",
        "user": user
    }))
    .expect("a game")
}

// --- the test's world (the TS module variables and beforeEach) ---------------------------------------------------

struct T {
    dir: TempDir,
    world: SharedWorld,
    settings: Arc<FakeSettings>,
    games: Arc<Mutex<HashMap<String, Game>>>,
    updates: Arc<Mutex<Vec<(String, GameUserPatch)>>>,
    running: Arc<Mutex<Option<String>>>,
    events: Mutex<Arc<EventBus>>,
    emitted: Arc<Mutex<Vec<PerformanceStatus>>>,
    services: Mutex<Vec<Arc<PerformanceService>>>,
    log: Mutex<Logger>,
}

impl T {
    fn new() -> T {
        let dir = tempfile::Builder::new()
            .prefix("playout-perfsvc-")
            .tempdir()
            .expect("a temp folder");
        let games = HashMap::from([
            (
                "g1".to_string(),
                game("g1", Some(PowerProfileId::Performance)),
            ),
            ("g2".to_string(), game("g2", None)),
        ]);
        let events = Arc::new(EventBus::default());
        let emitted: Arc<Mutex<Vec<PerformanceStatus>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let emitted = emitted.clone();
            let _ = events.on(PlayOutEventName::PerformanceStatus, move |event| {
                if let PlayOutEvent::PerformanceStatus(status) = event {
                    emitted.lock().push(status.clone());
                }
            });
        }
        T {
            dir,
            world: Arc::new(Mutex::new(make_world())),
            settings: Arc::new(FakeSettings {
                settings: Mutex::new(default_settings()),
                listeners: Arc::new(Mutex::new(Vec::new())),
                next: Mutex::new(0),
            }),
            games: Arc::new(Mutex::new(games)),
            updates: Arc::new(Mutex::new(Vec::new())),
            running: Arc::new(Mutex::new(None)),
            events: Mutex::new(events),
            emitted,
            services: Mutex::new(Vec::new()),
            log: Mutex::new(Logger::silent()),
        }
    }

    fn w(&self) -> MutexGuard<'_, World> {
        self.world.lock()
    }

    /// `settings.performance.x = ...` before anything listens: changed in place, nobody is told.
    fn edit(&self, change: impl FnOnce(&mut PerformanceSettings)) {
        change(&mut self.settings.settings.lock().performance);
    }

    fn set_settings(&self, change: impl FnOnce(&mut PerformanceSettings)) {
        let settings = {
            let mut settings = self.settings.settings.lock();
            change(&mut settings.performance);
            settings.clone()
        };
        let listeners: Vec<SettingsListener> = self
            .settings
            .listeners
            .lock()
            .iter()
            .map(|(_, l)| l.clone())
            .collect();
        for l in listeners {
            l(&settings);
        }
    }

    /// The log from here on, read by the test (TS replaced `quiet.warn` / `quiet.info`).
    fn capture(&self) -> LogCapture {
        let lines: Lines = Arc::new(Mutex::new(Vec::new()));
        let guard = tracing::subscriber::set_default(CaptureSubscriber {
            lines: lines.clone(),
        });
        *self.log.lock() = create_logger("performance-test");
        LogCapture {
            lines,
            _guard: guard,
        }
    }

    fn service(&self) -> Arc<PerformanceService> {
        let s = Arc::new(create_performance_service(PerformanceServiceDeps {
            settings: self.settings.clone(),
            library: Arc::new(FakeLibrary {
                games: self.games.clone(),
                updates: self.updates.clone(),
            }),
            launcher: Arc::new(FakeLauncher {
                w: self.world.clone(),
                running: self.running.clone(),
            }),
            events: self.events.lock().clone(),
            log: self.log.lock().clone(),
            data_dir: self.dir.path().to_path_buf(),
            set_power_mode: None,
            io: Some(fake_io(&self.world).into()),
        }));
        self.services.lock().push(s.clone());
        s
    }

    /// Everything queued so far has ended (TS: twenty turns of the event loop).
    async fn settle(&self) {
        let services: Vec<Arc<PerformanceService>> = self.services.lock().clone();
        for _ in 0..2 {
            for s in &services {
                s.idle().await;
            }
        }
    }

    fn new_events(&self) {
        *self.events.lock() = Arc::new(EventBus::default());
    }

    fn start_session(&self, id: &str) {
        *self.running.lock() = Some(id.to_string());
        let events = self.events.lock().clone();
        events.emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
            game_id: id.to_string(),
            started_at: "2026-11-12T10:00:00Z".to_string(),
        }));
    }

    fn end_session(&self, id: &str) {
        *self.running.lock() = None;
        let events = self.events.lock().clone();
        events.emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
            game_id: id.to_string(),
            started_at: "2026-11-12T10:00:00Z".to_string(),
            ended_at: "2026-11-12T11:00:00Z".to_string(),
            minutes: 60,
        }));
    }

    /// Calls the timers whose interval `wanted` accepts (never with the world locked).
    fn fire(&self, wanted: impl Fn(u64) -> bool) {
        let timers: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let w = self.w();
            w.intervals
                .iter()
                .filter(|(_, ms)| wanted(**ms))
                .filter_map(|(id, _)| w.timers.get(id).cloned())
                .collect()
        };
        for f in timers {
            f();
        }
    }

    /// `world.timers.forEach((fn) => fn())`.
    fn fire_all(&self) {
        self.fire(|_| true);
    }

    /// Runs Dynamic TDP's 1 s tick `n` times (the clock moves a second each time).
    async fn tick(&self, n: usize) {
        for _ in 0..n {
            self.w().now += 1_000;
            self.fire(|ms| ms == TICK_MS);
            self.settle().await;
        }
    }

    fn timer_for(&self, ms: u64) -> Option<u64> {
        self.w()
            .intervals
            .iter()
            .find(|(_, m)| **m == ms)
            .map(|(id, _)| *id)
    }

    fn timers(&self) -> usize {
        self.w().timers.len()
    }

    fn intervals(&self) -> Vec<u64> {
        self.w().intervals.values().copied().collect()
    }

    /// Fires the HELPER_RECHECK_MS timer (which must be running).
    async fn recheck(&self) {
        let id = self.timer_for(HELPER_RECHECK_MS);
        assert!(id.is_some());
        let f = id.and_then(|id| self.w().timers.get(&id).cloned());
        if let Some(f) = f {
            f();
        }
        self.settle().await;
    }

    fn calls(&self) -> Vec<String> {
        self.w().helper_calls.clone()
    }

    fn calls_with(&self, prefix: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c.starts_with(prefix))
            .collect()
    }

    fn sets(&self) -> Vec<String> {
        self.calls_with("set")
    }

    fn infos(&self) -> usize {
        self.calls().iter().filter(|c| *c == "info").count()
    }

    fn mode(&self) -> WindowsPowerMode {
        self.w().mode
    }

    fn powercfg(&self) -> Vec<Vec<String>> {
        self.w().powercfg.clone()
    }

    fn set_info(&self, key: &str, value: Value) {
        self.w().helper_info.insert(key.to_string(), value);
    }

    /// `world.helperInfo = { ...world.helperInfo, version: 2 }`.
    fn dynamic_helper(&self) {
        self.set_info("version", json!(2));
    }

    fn updates(&self) -> Vec<(String, Value)> {
        self.updates
            .lock()
            .iter()
            .map(|(id, patch)| (id.clone(), serde_json::to_value(patch).expect("a patch")))
            .collect()
    }

    fn with_watts(&self, watts: Option<f64>, boost: Option<f64>) {
        self.edit(|p| custom(p, |c| (c.watts, c.boost_watts) = (watts, boost)));
    }

    /// A game session with Dynamic TDP running (the helper at protocol 2).
    async fn in_game(&self) -> Arc<PerformanceService> {
        self.dynamic_helper();
        let s = self.service();
        s.start();
        self.settle().await;
        self.start_session("g2");
        self.settle().await;
        self.tick(5).await;
        let st = s.status();
        assert_eq!(st.active, Some(PowerChoice::Dynamic));
        assert_eq!(st.game_id.as_deref(), Some("g2"));
        assert_eq!(helper(&st), Some("ready"));
        s
    }
}

fn profile(
    p: &mut PerformanceSettings,
    id: PowerProfileId,
    change: impl FnOnce(&mut PowerProfileConfig),
) {
    change(
        p.profiles
            .get_mut(&id)
            .expect("every profile is in the defaults"),
    );
}

fn custom(p: &mut PerformanceSettings, change: impl FnOnce(&mut PowerProfileConfig)) {
    profile(p, PowerProfileId::Custom, change);
}

/// `(active, source)` as the strings of the TS expectations.
fn act(s: &PerformanceStatus) -> (Option<&'static str>, Option<&'static str>) {
    (
        s.active.map(|active| active.as_str()),
        s.source.map(|source| source.as_str()),
    )
}

fn active(s: &PerformanceStatus) -> Option<&'static str> {
    s.active.map(|active| active.as_str())
}

fn helper(s: &PerformanceStatus) -> Option<&'static str> {
    s.helper.map(|helper| helper.as_str())
}

fn game_profile(s: &PerformanceStatus) -> Option<&'static str> {
    s.game_profile.map(|profile| profile.as_str())
}

fn target(s: &PerformanceStatus) -> Option<i64> {
    s.dynamic.as_ref().map(|d| d.target_fps)
}

fn fps(target_fps: u32) -> Option<ApplyPowerProfileOptions> {
    Some(ApplyPowerProfileOptions {
        target_fps: Some(target_fps),
    })
}

const OFF: (Option<&str>, Option<&str>) = (None, None);

// --- performance service: profiles ------------------------------------------------------------------------------

#[tokio::test]
async fn changes_nothing_and_asks_the_power_helper_nothing_at_start_with_no_game() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert!(t.powercfg().is_empty());
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    // Only whether the helper is installed is read (for Settings); it is not started or asked.
    assert!(t.calls().is_empty());
    assert_eq!(t.timers(), 0);
    assert!(!t.emitted.lock().is_empty());
    let watts = s.status().watts;
    assert_eq!(watts.state, WattsBackendStatusState::Ready);
    assert_eq!(watts.method.as_deref(), Some("intel-msr"));
}

#[tokio::test]
async fn applies_the_default_profile_only_in_a_game_and_puts_windows_back_after_it() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("silent"), Some("default")));
    assert_eq!(st.game_id.as_deref(), Some("g2"));
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    assert!(t
        .powercfg()
        .iter()
        .any(|a| a[0] == "/setacvalueindex" && a[4] == "60"));
    // On the plan that was read, by GUID.
    assert!(t.powercfg().iter().all(|a| a[1] == PLAN));
    t.end_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
}

#[tokio::test]
async fn says_so_and_changes_nothing_when_windows_settings_could_not_be_read_first_then_retries() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    // The first read is the watts detection (is the power helper there?); the second is the profile's.
    t.w().fail_reads = 2;
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(active(&st), Some("silent"));
    assert_eq!(
        st.error.as_deref(),
        Some("Could not read Windows' power settings first, so they were left as they are.")
    );
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    assert!(t.powercfg().is_empty());
    let st = s.apply(PowerChoice::Silent, None, None).await.unwrap();
    assert_eq!(st.error, None);
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    s.apply(NONE, None, None).await.unwrap();
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
}

#[tokio::test]
async fn applies_the_games_own_profile_at_session_start_and_puts_windows_own_back_at_session_end() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g1");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("performance"), Some("game")));
    assert_eq!(st.game_id.as_deref(), Some("g1"));
    assert_eq!(game_profile(&st), Some("performance"));
    assert_eq!(t.mode(), WindowsPowerMode::Performance);
    t.end_session("g1");
    t.settle().await;
    // Not the default (Silent): Windows as it was before the game.
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(s.status().game_id, None);
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
}

#[tokio::test]
async fn uses_the_default_for_games_without_a_profile_or_when_per_game_profiles_are_off() {
    let t = T::new();
    t.edit(|p| {
        p.default_profile = PerformanceSettingsDefaultProfile::Silent;
        p.per_game = false;
    });
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g1");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("silent"), Some("default")));
    assert_eq!(st.game_id.as_deref(), Some("g1"));
}

#[tokio::test]
async fn keeps_a_pick_in_the_overlay_for_that_game_only_and_changes_nothing_outside_games() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    // Outside games a pick is not put in effect.
    assert_eq!(
        act(&s.apply(PowerChoice::Custom, None, None).await.unwrap()),
        OFF
    );
    assert!(t.powercfg().is_empty());
    t.start_session("g2");
    t.settle().await;
    // No game profile and the default ('auto' without a ready helper): Windows as it was.
    assert_eq!(act(&s.status()), OFF);
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(act(&s.status()), (Some("custom"), Some("manual")));
    t.end_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    // The next game starts with its own or the default again, not the earlier pick.
    t.start_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
}

#[tokio::test]
async fn saves_a_profile_as_the_running_games_own_and_clears_it() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s
        .apply(PowerChoice::Silent, Some(Some("g2")), None)
        .await
        .unwrap();
    assert_eq!(
        t.updates(),
        vec![(
            "g2".to_string(),
            json!({ "user": { "performance": { "profile": "silent" } } })
        )]
    );
    assert_eq!(act(&st), (Some("silent"), Some("game")));
    assert_eq!(game_profile(&st), Some("silent"));
    let cleared = s.apply(NONE, Some(None), None).await.unwrap();
    assert_eq!(
        t.updates()[1],
        ("g2".to_string(), json!({ "user": { "performance": null } }))
    );
    assert_eq!(act(&cleared), OFF);
    assert_eq!(cleared.game_profile, None);
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
}

#[tokio::test]
async fn null_clears_the_running_games_profile_whatever_profile_is_applied_now() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Silent, Some(Some("g2")), None)
        .await
        .unwrap();
    let st = s
        .apply(PowerChoice::Performance, Some(None), None)
        .await
        .unwrap();
    assert_eq!(
        t.updates()[1],
        ("g2".to_string(), json!({ "user": { "performance": null } }))
    );
    assert_eq!(act(&st), (Some("performance"), Some("manual")));
}

#[tokio::test]
async fn saves_for_a_game_that_is_not_running_in_a_game_it_also_goes_on_now_as_a_manual_choice() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    let st = s
        .apply(PowerChoice::Performance, Some(Some("g2")), None)
        .await
        .unwrap();
    assert_eq!(
        t.updates(),
        vec![(
            "g2".to_string(),
            json!({ "user": { "performance": { "profile": "performance" } } })
        )]
    );
    assert_eq!(act(&st), OFF);
    assert!(t.powercfg().is_empty());
    t.games.lock().insert("g3".to_string(), game("g3", None));
    t.start_session("g3");
    t.settle().await;
    let in_game = s
        .apply(PowerChoice::Silent, Some(Some("g2")), None)
        .await
        .unwrap();
    assert_eq!(
        t.updates().last().cloned(),
        Some((
            "g2".to_string(),
            json!({ "user": { "performance": { "profile": "silent" } } })
        ))
    );
    assert_eq!(act(&in_game), (Some("silent"), Some("manual")));
    assert_eq!(in_game.game_id.as_deref(), Some("g3"));
}

#[tokio::test]
async fn puts_nothing_in_effect_when_settings_change_outside_games_re_applies_the_profile_in_effect_in_a_game(
) {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    t.set_settings(|p| p.default_profile = PerformanceSettingsDefaultProfile::Performance);
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert!(t.powercfg().is_empty());
    t.start_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("performance"), Some("default")));
    let before = t.powercfg().len();
    t.set_settings(|p| profile(p, PowerProfileId::Performance, |c| c.cpu_max_percent = 90.0));
    t.settle().await;
    assert!(t.powercfg()[before..].iter().any(|a| a[4] == "90"));
}

#[tokio::test]
async fn puts_windows_back_on_dispose() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    s.dispose().await;
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
}

#[tokio::test]
async fn restores_at_start_what_a_crash_left_on_watts_too_and_applies_no_default() {
    let t = T::new();
    t.edit(|p| {
        p.default_profile = PerformanceSettingsDefaultProfile::Custom;
        custom(p, |c| {
            c.power_mode = WindowsPowerMode::Efficiency;
            c.watts = Some(15.0);
            c.boost_watts = Some(25.0);
        });
    });
    let first = t.service();
    first.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    assert_eq!(t.w().watts, Some(15.0));
    // PlayOut died during the game, without dispose; the next start has no session.
    *t.running.lock() = None;
    {
        let mut w = t.w();
        w.helper_calls.clear();
        w.timers.clear();
        w.intervals.clear();
    }
    t.new_events();
    let second = t.service();
    second.start();
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    assert!(t.calls().contains(&"restore".to_string()));
    assert_eq!(t.w().watts, None);
    assert_eq!(act(&second.status()), OFF);
    assert_eq!(t.timers(), 0);
    // A start after a clean exit asks the helper nothing.
    t.w().helper_calls.clear();
    let third = t.service();
    third.start();
    t.settle().await;
    assert!(t.calls().is_empty());
}

// --- performance service: watts -----------------------------------------------------------------------------------

#[tokio::test]
async fn sets_clamped_watts_through_the_helper_and_re_applies_them_every_30_s_only_during_the_game()
{
    let t = T::new();
    t.with_watts(Some(80.0), Some(10.0));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    // clamped to 45; boost must stay 1 W above, so PL1 44
    assert!(t.calls().contains(&"set 44 45".to_string()));
    assert_eq!(t.sets().len(), 1);
    assert_eq!(t.timers(), 1);
    t.fire_all();
    t.settle().await;
    assert_eq!(t.sets().len(), 2);
    s.resume().await.unwrap();
    assert_eq!(t.sets().len(), 3);
    assert_eq!(WATTS_REAPPLY_MS, 30_000);
    // After the game: the firmware's watts back, no re-apply timer, and a resume writes nothing.
    t.end_session("g2");
    t.settle().await;
    assert_eq!(t.calls().last().map(String::as_str), Some("restore"));
    assert!(!t.intervals().contains(&WATTS_REAPPLY_MS));
    s.resume().await.unwrap();
    assert_eq!(t.sets().len(), 3);
}

#[tokio::test]
async fn gives_the_watts_back_at_session_end_even_after_a_missed_helper_read_forgot_them() {
    let t = T::new();
    t.with_watts(Some(8.0), Some(12.0));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(t.w().watts, Some(8.0));
    // The helper misses one read as the profile goes on again: PlayOut stops writing, the 8 W stay in force.
    t.w().info_fails = 1;
    t.set_settings(|p| custom(p, |c| (c.watts, c.boost_watts) = (Some(20.0), Some(30.0))));
    t.settle().await;
    assert_eq!(t.w().watts, Some(8.0));
    t.w().helper_calls.clear();
    t.end_session("g2");
    t.settle().await;
    // Not left to the helper's own restore (it runs only once PlayOut is gone).
    assert!(t.calls().contains(&"restore".to_string()));
    assert_eq!(t.w().watts, None);
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn retries_a_failed_restore_outside_games_until_the_watts_are_back_and_applies_nothing() {
    let t = T::new();
    t.with_watts(Some(8.0), Some(12.0));
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    t.w().restore_fails = 1;
    t.end_session("g2");
    t.settle().await;
    assert_eq!(t.w().watts, Some(8.0));
    assert_eq!(act(&s.status()), OFF);
    // Only the recheck runs (no watts re-apply), and its tick gives the watts back.
    assert_eq!(t.intervals(), vec![HELPER_RECHECK_MS]);
    t.fire_all();
    t.settle().await;
    assert_eq!(t.w().watts, None);
    assert_eq!(t.timers(), 0);
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(s.status().error, None);
    assert_eq!(t.sets().len(), 1);
}

#[tokio::test]
async fn retries_watts_a_crash_left_at_the_next_start_when_the_first_restore_fails() {
    let t = T::new();
    t.with_watts(Some(8.0), Some(12.0));
    let first = t.service();
    first.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    first.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(t.w().watts, Some(8.0));
    // PlayOut died during the game; at the next start the helper does not answer the first restore.
    *t.running.lock() = None;
    {
        let mut w = t.w();
        w.timers.clear();
        w.intervals.clear();
        w.restore_fails = 1;
    }
    t.new_events();
    let second = t.service();
    second.start();
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    assert_eq!(t.w().watts, Some(8.0));
    t.fire_all();
    t.settle().await;
    assert_eq!(t.w().watts, None);
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn gives_watts_back_at_the_next_start_when_the_restore_on_exit_failed() {
    let t = T::new();
    t.with_watts(Some(8.0), Some(12.0));
    let first = t.service();
    first.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    first.apply(PowerChoice::Custom, None, None).await.unwrap();
    t.w().restore_fails = 1;
    first.dispose().await;
    assert_eq!(t.w().watts, Some(8.0));
    *t.running.lock() = None;
    {
        let mut w = t.w();
        w.timers.clear();
        w.intervals.clear();
        w.helper_calls.clear();
    }
    t.new_events();
    let second = t.service();
    second.start();
    t.settle().await;
    assert!(t.calls().contains(&"restore".to_string()));
    assert_eq!(t.w().watts, None);
    // Done: a later start asks the helper nothing.
    t.w().helper_calls.clear();
    let third = t.service();
    third.start();
    t.settle().await;
    assert!(t.calls().is_empty());
}

#[tokio::test]
async fn puts_the_watts_back_when_the_next_profile_has_none_and_stops_the_timer() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert!(t.calls().contains(&"set 15 25".to_string()));
    s.apply(PowerChoice::Balanced, None, None).await.unwrap();
    assert_eq!(t.calls().last().map(String::as_str), Some("restore"));
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn does_not_touch_watts_when_they_are_off_in_settings_nor_start_the_helper() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    t.edit(|p| p.use_watts = false);
    let s = t.service();
    s.start();
    t.settle().await;
    assert!(t.calls().is_empty());
    let watts = s.status().watts;
    assert_eq!(watts.state, WattsBackendStatusState::Ready);
    assert_eq!(watts.method.as_deref(), Some("intel-msr"));
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert!(t.sets().is_empty());
}

#[tokio::test]
async fn reports_a_locked_msr_as_unsupported_with_the_reason_and_sets_nothing() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    t.set_info("locked", json!(true));
    t.set_info("message", json!("locked by the firmware"));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(st.watts.state, WattsBackendStatusState::Unsupported);
    assert_eq!(st.watts.message.as_deref(), Some("locked by the firmware"));
    assert!(t.sets().is_empty());
}

#[tokio::test]
async fn does_not_keep_asking_a_helper_that_can_never_be_ready_a_locked_cpu_no_recheck_timer() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    t.set_info("locked", json!(true));
    t.set_info("message", json!("locked by the firmware"));
    let s = t.service();
    s.start();
    t.settle().await;
    // The factory default 'auto' depends on the helper; a locked CPU is 'unsupported', not 'not answering'.
    s.refresh().await.unwrap();
    assert_eq!(s.status().watts.state, WattsBackendStatusState::Unsupported);
    assert!(!t.intervals().contains(&HELPER_RECHECK_MS));
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn uses_the_asus_firmware_without_the_helper_when_it_has_pl1_pl2() {
    let t = T::new();
    t.with_watts(Some(20.0), None);
    t.w().asus = Some(AsusProbe {
        vivo: -1,
        rog: 0x10000,
        pl1: 0x10000,
        pl2: 0x10000,
    });
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let watts = s.status().watts;
    assert_eq!(watts.state, WattsBackendStatusState::Ready);
    assert_eq!(watts.method.as_deref(), Some("asus-wmi"));
    assert_eq!(watts.min_watts, Some(5.0));
    assert_eq!(watts.max_watts, Some(150.0));
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert!(t.w().atk.contains(&(0x0012_00a3, 20)));
    assert!(t.w().atk.contains(&(0x0012_00a0, 21)));
    assert!(t.calls().is_empty());
}

#[tokio::test]
async fn is_unsupported_on_an_amd_cpu_it_does_not_know() {
    let t = T::new();
    t.w().caption = "AMD64 Family 25 Model 33 Stepping 0".to_string();
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(s.status().watts.state, WattsBackendStatusState::Unsupported);
}

#[tokio::test]
async fn installs_the_helper_for_this_cpu_then_applies_the_active_profiles_watts() {
    let t = T::new();
    {
        let mut w = t.w();
        w.helper = HelperInstallState::Missing;
        w.caption = "AMD64 Family 25 Model 116 Stepping 1".to_string();
        w.helper_info = object(json!({
            "method": "ryzen-smu",
            "cpu": "Ryzen Z1",
            "minWatts": 5,
            "maxWatts": 65
        }));
    }
    t.with_watts(Some(15.0), Some(25.0));
    let s = t.service();
    s.start();
    t.settle().await;
    let watts = s.status().watts;
    assert_eq!(watts.state, WattsBackendStatusState::NotInstalled);
    assert_eq!(watts.method.as_deref(), Some("ryzen-smu"));
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert!(t.calls().is_empty());
    let st = s.install_helper().await.unwrap();
    assert_eq!(
        t.w().installs,
        vec![(HelperModule::RyzenSmu, SID.to_string())]
    );
    // The install started the SYSTEM task: PlayOut waits for its pipe, it never starts the helper itself.
    assert_eq!(t.calls()[0], format!("wait {HELPER_START_MS}"));
    assert_eq!(st.watts.state, WattsBackendStatusState::Ready);
    assert_eq!(st.watts.method.as_deref(), Some("ryzen-smu"));
    assert!(t.calls().contains(&"set 15 25".to_string()));
}

#[tokio::test]
async fn removes_the_helper_after_putting_the_watts_back() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    let st = s.remove_helper().await.unwrap();
    let calls = t.calls();
    assert_eq!(calls[calls.len() - 2..], ["restore", "close"]);
    assert_eq!(t.w().removes, 1);
    assert_eq!(st.watts.state, WattsBackendStatusState::NotInstalled);
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn puts_the_watts_back_on_dispose() {
    let t = T::new();
    t.with_watts(Some(15.0), Some(25.0));
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Custom);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.dispose().await;
    assert!(t.calls().contains(&"restore".to_string()));
    assert_eq!(t.timers(), 0);
}

// --- performance service: Dynamic TDP -----------------------------------------------------------------------------

#[tokio::test]
async fn is_the_default_with_a_ready_helper_nothing_outside_games_windows_keeps_its_watts() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert!(t.sets().is_empty());
    assert!(t.calls().is_empty());
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    t.end_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(t.calls().last().map(String::as_str), Some("restore"));
    // No controller, re-apply or recheck timer is left running after the game.
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn auto_with_no_game_changes_none_of_windows_settings_neutral_only_during_a_game_then_put_back(
) {
    let t = T::new();
    t.dynamic_helper();
    t.w().mode = WindowsPowerMode::Performance;
    assert_eq!(
        t.settings.get().performance.default_profile,
        PerformanceSettingsDefaultProfile::Auto
    );
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert!(t.powercfg().is_empty());
    assert_eq!(t.mode(), WindowsPowerMode::Performance);
    assert!(t.sets().is_empty());
    // In a game the no-driver part goes neutral (balanced power mode, CPU 100 %, boost on)...
    t.start_session("g2");
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    assert!(!t.powercfg().is_empty());
    // ...and Windows' own comes back after it.
    t.end_session("g2");
    t.settle().await;
    assert_eq!(t.mode(), WindowsPowerMode::Performance);
    assert_eq!(act(&s.status()), OFF);
}

#[tokio::test]
async fn needs_protocol_2_an_older_helper_is_outdated_and_the_default_stays_windows_as_it_is() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("outdated"));
    assert_eq!(st.dynamic, None);
}

#[tokio::test]
async fn is_not_offered_with_asus_firmware_watts_or_with_watts_off() {
    let t = T::new();
    t.w().asus = Some(AsusProbe {
        vivo: -1,
        rog: 0x10000,
        pl1: 0x10000,
        pl2: 0x10000,
    });
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(helper(&s.status()), Some("none"));

    let other = t.service();
    t.w().asus = None;
    t.edit(|p| p.use_watts = false);
    other.start();
    t.settle().await;
    let st = other.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("none"));
}

#[tokio::test]
async fn measures_the_game_moves_the_watts_toward_the_target_and_puts_them_back_after_the_game() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert!(t.calls().contains(&"fpsStart 4242,4343".to_string()));
    // Starts in the middle of 5-45 W, with boost 5 W above.
    assert_eq!(t.sets()[0], "set 25 30");
    let st = s.status();
    assert_eq!(active(&st), Some("dynamic"));
    assert_eq!(st.game_id.as_deref(), Some("g2"));
    // 4 fps per watt: 25 W gives 100 fps, more than 60: it lowers, 1 W at a time.
    t.tick(30).await;
    let last = t.sets().last().cloned().expect("a write");
    let w: f64 = last
        .split(' ')
        .nth(1)
        .and_then(|watts| watts.parse().ok())
        .expect("the watts written");
    assert!(w < 25.0);
    let dynamic = s.status().dynamic.expect("Dynamic TDP's readout");
    assert_eq!(dynamic.target_fps, 60);
    assert_eq!(dynamic.watts, Some(w));
    assert!(dynamic.fps.expect("a frame rate") > 60.0);
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    // The 30 s re-apply writes the value Dynamic TDP set last.
    t.fire(|ms| ms == WATTS_REAPPLY_MS);
    t.settle().await;
    assert_eq!(t.sets().last(), Some(&last));
    t.end_session("g2");
    t.settle().await;
    assert!(t.calls().contains(&"fpsStop".to_string()));
    assert_eq!(t.calls().last().map(String::as_str), Some("restore"));
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(t.timers(), 0);
    let before = t.calls().len();
    t.tick(3).await;
    assert_eq!(t.calls().len(), before);
}

#[tokio::test]
async fn keeps_a_games_own_target_and_uses_it_while_that_game_runs() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s
        .apply(PowerChoice::Dynamic, Some(Some("g2")), fps(45))
        .await
        .unwrap();
    let saved = (
        "g2".to_string(),
        json!({ "user": { "performance": { "profile": "dynamic", "targetFps": 45 } } }),
    );
    assert_eq!(t.updates().last(), Some(&saved));
    assert_eq!(act(&st), (Some("dynamic"), Some("game")));
    assert_eq!(game_profile(&st), Some("dynamic"));
    assert_eq!(st.game_target_fps, Some(45));
    assert_eq!(target(&st), Some(45));
    // Picking it again for the game keeps the target it had.
    s.apply(PowerChoice::Dynamic, Some(Some("g2")), None)
        .await
        .unwrap();
    assert_eq!(t.updates().last(), Some(&saved));
    // A target out of range is clamped.
    let st = s
        .apply(PowerChoice::Dynamic, None, fps(1000))
        .await
        .unwrap();
    assert_eq!(target(&st), Some(240));
}

#[tokio::test]
async fn a_manual_target_lasts_until_settings_change_the_target() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.apply(PowerChoice::Dynamic, None, fps(40)).await.unwrap();
    assert_eq!(target(&st), Some(40));
    t.set_settings(|p| p.dynamic.target_fps = 90);
    t.settle().await;
    assert_eq!(target(&s.status()), Some(90));
    // A pick lasts for that game only.
    s.apply(PowerChoice::Dynamic, None, fps(40)).await.unwrap();
    t.end_session("g2");
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(target(&s.status()), Some(90));
}

#[tokio::test]
async fn waits_for_the_game_processes_and_starts_measuring_once_they_appear() {
    let t = T::new();
    t.dynamic_helper();
    t.w().pids = Vec::new();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert!(t.calls_with("fpsStart").is_empty());
    assert_eq!(
        s.status().dynamic.map(|d| d.state),
        Some(DynamicTdpStatusState::Measuring)
    );
    t.w().pids = vec![5555];
    t.tick(6).await;
    assert!(t.calls().contains(&"fpsStart 5555".to_string()));
}

#[tokio::test]
async fn falls_back_to_balanced_for_a_game_whose_own_profile_is_dynamic_tdp_when_the_helper_is_not_ready(
) {
    let t = T::new();
    t.games.lock().insert(
        "g3".to_string(),
        game_with(
            "g3",
            json!({ "performance": { "profile": "dynamic", "targetFps": 30 } }),
        ),
    );
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g3");
    t.settle().await;
    let st = s.status();
    assert_eq!(active(&st), Some("balanced"));
    assert_eq!(helper(&st), Some("outdated"));
    assert!(t.calls_with("fps").is_empty());
}

#[tokio::test]
async fn turns_the_auto_default_on_once_the_helper_answers_but_never_over_a_manual_off() {
    let t = T::new();
    t.dynamic_helper();
    t.w().helper = HelperInstallState::Missing;
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("missing"));
    // The helper is there now (it was still starting, or was installed): the next refresh picks it up.
    t.w().helper = HelperInstallState::Installed;
    let st = s.refresh().await.unwrap();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    s.apply(NONE, None, None).await.unwrap();
    let st = s.refresh().await.unwrap();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("ready"));
}

#[tokio::test]
async fn keeps_windows_own_picked_by_hand_when_watts_are_turned_off_and_on_again() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(active(&s.status()), Some("dynamic"));
    s.apply(NONE, None, None).await.unwrap();
    let written = t.sets().len();
    t.set_settings(|p| p.use_watts = false);
    t.settle().await;
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    assert_eq!(act(&s.status()), OFF);
    assert_eq!(t.sets().len(), written);
}

#[tokio::test]
async fn re_applies_the_default_when_watts_are_turned_back_on_and_the_default_is_in_effect() {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| p.use_watts = false);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(s.status().active, None);
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("default")));
}

#[tokio::test]
async fn backs_off_restarting_a_presentmon_that_keeps_stopping_5_s_15_s_60_s_logs_once_and_starts_over_with_frames(
) {
    let t = T::new();
    t.dynamic_helper();
    let log = t.capture();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let starts = || t.calls_with("fpsStart").len();
    assert_eq!(starts(), 1);
    t.w().fps_running = false;
    let mut at: Vec<i64> = Vec::new();
    let t0 = t.w().now;
    for _ in 0..120 {
        let before = starts();
        t.tick(1).await;
        if starts() > before {
            at.push(t.w().now - t0);
        }
    }
    // Restarts 5 s, then 15 s, then 60 s after each stop (the pid rescan runs every 5 s, so up to 5 s later).
    assert_eq!(at.len(), 3);
    let gaps = [at[0], at[1] - at[0], at[2] - at[1]];
    for (i, g) in gaps.into_iter().enumerate() {
        assert!(g >= FPS_RESTART_BACKOFF_MS[i]);
        assert!(g <= FPS_RESTART_BACKOFF_MS[i] + 6_000);
    }
    assert_eq!(
        log.at(tracing::Level::WARN)
            .iter()
            .filter(|m| m.contains("measuring frames stopped"))
            .count(),
        1
    );
    // Other processes to measure: started at once.
    t.w().pids = vec![7777];
    let before = starts();
    t.tick(6).await;
    assert_eq!(starts(), before + 1);
    assert_eq!(
        t.calls_with("fpsStart").last().map(String::as_str),
        Some("fpsStart 7777")
    );
}

#[tokio::test]
async fn a_failed_dynamic_tdp_start_drops_the_custom_watts_it_replaced_no_stale_re_apply() {
    let t = T::new();
    t.dynamic_helper();
    t.with_watts(Some(20.0), Some(25.0));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(t.sets().last().map(String::as_str), Some("set 20 25"));
    // The helper is gone now: Dynamic TDP cannot start, and 'dynamic' goes on as Balanced (no watts) instead.
    t.w().helper = HelperInstallState::Missing;
    let st = s.apply(PowerChoice::Dynamic, None, None).await.unwrap();
    assert_eq!(act(&st), (Some("balanced"), Some("manual")));
    assert_eq!(helper(&st), Some("missing"));
    let count = t.sets().len();
    t.fire(|ms| ms == WATTS_REAPPLY_MS);
    t.settle().await;
    assert_eq!(t.sets().len(), count);
    assert!(!t.intervals().contains(&WATTS_REAPPLY_MS));
}

#[tokio::test]
async fn a_failed_dynamic_tdp_start_in_a_game_still_makes_the_no_driver_part_neutral_no_profile_left_over(
) {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| {
        custom(p, |c| {
            c.power_mode = WindowsPowerMode::Efficiency;
            c.cpu_max_percent = 60.0;
        })
    });
    t.games.lock().insert("g3".to_string(), game("g3", None));
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    // Custom by hand in a game: efficiency mode, CPU at 60 %.
    s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    // The helper is gone by the time another game replaces it: 'auto' still resolves to Dynamic TDP from the
    // cached state.
    {
        let mut w = t.w();
        w.helper = HelperInstallState::Missing;
        w.powercfg.clear();
    }
    t.start_session("g3");
    t.settle().await;
    // Dynamic TDP found no helper: 'auto' goes on as it is without one (Windows' own settings, as before Custom).
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(st.game_id.as_deref(), Some("g3"));
    assert_eq!(helper(&st), Some("missing"));
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    assert!(t
        .powercfg()
        .iter()
        .any(|a| a[0] == "/setacvalueindex" && a[4] == "100"));
}

#[tokio::test]
async fn writes_the_watts_again_on_the_next_tick_when_the_helper_failed_to_set_them() {
    let t = T::new();
    t.dynamic_helper();
    t.w().set_fails = 1;
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(t.sets(), ["set 25 30"]);
    assert_eq!(t.w().watts, None);
    t.tick(1).await;
    assert_eq!(t.sets(), ["set 25 30", "set 25 30"]);
    assert_eq!(t.w().watts, Some(25.0));
}

#[tokio::test]
async fn stops_measuring_and_puts_the_watts_back_on_dispose() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.dispose().await;
    assert!(t.calls().contains(&"fpsStop".to_string()));
    assert!(t.calls().contains(&"restore".to_string()));
    assert_eq!(t.timers(), 0);
}

// --- performance service: a helper that misses a read -------------------------------------------------------------

#[tokio::test]
async fn one_or_two_failed_reads_mid_game_leave_dynamic_tdp_running_untouched() {
    let t = T::new();
    let s = t.in_game().await;
    let controller = t.timer_for(TICK_MS);
    let writes = t.sets().len();
    t.w().info_fails = HELPER_LOSS_READS - 1;
    for _ in 0..HELPER_LOSS_READS - 1 {
        let st = s.refresh().await.unwrap();
        assert_eq!(active(&st), Some("dynamic"));
        assert_eq!(helper(&st), Some("ready"));
        assert_eq!(st.watts.state, WattsBackendStatusState::Error);
    }
    assert!(!t.calls().contains(&"fpsStop".to_string()));
    assert!(!t.calls().contains(&"restore".to_string()));
    assert_eq!(t.timer_for(TICK_MS), controller);
    t.tick(5).await;
    // Not restarted from the middle of the range: the controller goes on from where it was.
    assert!(!t.sets()[writes..].contains(&"set 25 30".to_string()));
    assert_ne!(
        s.status().dynamic.map(|d| d.state),
        Some(DynamicTdpStatusState::Idle)
    );
    // The overlay stops refreshing (watts not ready): PlayOut asks again on its own, and the helper answers.
    t.recheck().await;
    let st = s.status();
    assert_eq!(active(&st), Some("dynamic"));
    assert_eq!(helper(&st), Some("ready"));
    assert_eq!(st.watts.state, WattsBackendStatusState::Ready);
    assert_eq!(t.timer_for(TICK_MS), controller);
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn counts_misses_in_a_row_only_one_answer_starts_over() {
    let t = T::new();
    let s = t.in_game().await;
    let controller = t.timer_for(TICK_MS);
    t.w().info_fails = HELPER_LOSS_READS - 1;
    for _ in 0..HELPER_LOSS_READS - 1 {
        s.refresh().await.unwrap();
    }
    s.refresh().await.unwrap();
    t.w().info_fails = HELPER_LOSS_READS - 1;
    for _ in 0..HELPER_LOSS_READS - 1 {
        s.refresh().await.unwrap();
    }
    let st = s.status();
    assert_eq!(active(&st), Some("dynamic"));
    assert_eq!(helper(&st), Some("ready"));
    assert_eq!(t.timer_for(TICK_MS), controller);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn a_helper_gone_for_helper_loss_reads_reads_switches_dynamic_tdp_comes_back_once_it_answers_no_overlay(
) {
    let t = T::new();
    let s = t.in_game().await;
    t.w().info_fails = 99;
    s.refresh().await.unwrap();
    // Watts are no longer ready, so the overlay stops refreshing: the recheck timer carries on.
    for _ in 1..HELPER_LOSS_READS {
        t.recheck().await;
    }
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("none"));
    assert!(t.calls().contains(&"fpsStop".to_string()));
    assert_eq!(t.timer_for(TICK_MS), None);
    // Still waiting for the helper: asked again every HELPER_RECHECK_MS.
    t.recheck().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("none"));
    t.w().info_fails = 0;
    let before = t.sets().len();
    // The recheck backs off while nothing changes (every 1, 2, 4, then 8 ticks): the helper is asked within that.
    for _ in 0..HELPER_RECHECK_MAX_EVERY {
        if active(&s.status()) == Some("dynamic") {
            break;
        }
        t.recheck().await;
    }
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    assert!(t.timer_for(TICK_MS).is_some());
    assert!(t.sets().len() > before);
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn a_games_own_fallback_profile_goes_on_as_itself_after_a_confirmed_loss_and_dynamic_tdp_once_the_helper_answers(
) {
    let t = T::new();
    t.games
        .lock()
        .insert("g2".to_string(), game("g2", Some(PowerProfileId::Silent)));
    let s = t.in_game().await;
    t.w().info_fails = 99;
    for _ in 0..HELPER_LOSS_READS {
        s.refresh().await.unwrap();
    }
    let st = s.status();
    assert_eq!(act(&st), (Some("silent"), Some("game")));
    assert_eq!(helper(&st), Some("none"));
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    t.w().info_fails = 0;
    t.recheck().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("game")));
    assert_eq!(helper(&st), Some("ready"));
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn outdated_or_missing_switch_at_once_and_do_not_keep_asking() {
    let t = T::new();
    let s = t.in_game().await;
    t.set_info("version", json!(1));
    let st = s.refresh().await.unwrap();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("outdated"));
    assert_eq!(t.timer_for(TICK_MS), None);
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
    *t.running.lock() = None;
    *t.w() = make_world();
    t.new_events();
    let s = t.in_game().await;
    t.w().helper = HelperInstallState::Missing;
    let st = s.refresh().await.unwrap();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("missing"));
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn a_game_that_starts_while_a_read_missed_gets_dynamic_tdp_once_the_helper_answers() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.w().info_fails = 1;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(st.game_id.as_deref(), Some("g2"));
    assert_eq!(t.timer_for(TICK_MS), None);
    t.recheck().await;
    let st = s.status();
    assert_eq!(active(&st), Some("dynamic"));
    assert_eq!(helper(&st), Some("ready"));
    assert!(t.timer_for(TICK_MS).is_some());
    assert_ne!(
        st.dynamic.map(|d| d.state),
        Some(DynamicTdpStatusState::Idle)
    );
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn asks_nothing_again_on_its_own_outside_games_also_after_a_missed_read() {
    let t = T::new();
    t.dynamic_helper();
    t.w().info_fails = 99;
    let s = t.service();
    s.start();
    t.settle().await;
    s.refresh().await.unwrap();
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(st.watts.state, WattsBackendStatusState::Error);
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn installing_the_helper_outside_games_puts_nothing_in_effect() {
    let t = T::new();
    t.dynamic_helper();
    t.w().helper = HelperInstallState::Missing;
    let s = t.service();
    s.start();
    t.settle().await;
    let st = s.install_helper().await.unwrap();
    assert_eq!(act(&st), OFF);
    assert_eq!(helper(&st), Some("ready"));
    assert!(t.sets().is_empty());
    assert!(t.powercfg().is_empty());
    assert_eq!(t.timers(), 0);
}

#[tokio::test]
async fn turning_watts_off_or_removing_the_helper_counts_at_once_and_stops_asking() {
    let t = T::new();
    let s = t.in_game().await;
    t.w().info_fails = 1;
    s.refresh().await.unwrap();
    assert!(t.timer_for(HELPER_RECHECK_MS).is_some());
    t.set_settings(|p| p.use_watts = false);
    t.settle().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("none"));
    assert_eq!(t.timer_for(TICK_MS), None);
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    let st = s.status();
    assert_eq!(active(&st), Some("dynamic"));
    assert_eq!(helper(&st), Some("ready"));
    t.w().info_fails = 1;
    s.refresh().await.unwrap();
    s.remove_helper().await.unwrap();
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("missing"));
    assert_eq!(t.timer_for(HELPER_RECHECK_MS), None);
    s.dispose().await;
    assert_eq!(t.timers(), 0);
}

// --- performance service: no fallback profiles with the power helper ---------------------------------------------

#[tokio::test]
async fn runs_a_fallback_profile_saved_before_the_helper_as_dynamic_tdp_default_a_games_own_a_pick_logged_once(
) {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let log = t.capture();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("default")));
    assert_ne!(t.mode(), WindowsPowerMode::Efficiency);
    t.end_session("g2");
    t.settle().await;
    // g1's own profile is Performance: it runs, and shows, as Dynamic TDP.
    t.start_session("g1");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("game")));
    assert_eq!(game_profile(&st), Some("dynamic"));
    t.end_session("g1");
    t.settle().await;
    t.start_session("g1");
    t.settle().await;
    let infos = log.at(tracing::Level::INFO);
    let said = |what: &str| infos.iter().filter(|m| m.contains(what)).count();
    assert_eq!(said("performance is not offered"), 1);
    assert_eq!(said("silent is not offered"), 1);
    // A pick of a fallback profile (an old client) is Dynamic TDP too, and kept as Dynamic TDP for the game.
    let st = s
        .apply(PowerChoice::Balanced, Some(Some("g1")), None)
        .await
        .unwrap();
    assert_eq!(active(&st), Some("dynamic"));
    let (id, patch) = t.updates().last().cloned().expect("an update");
    assert_eq!(id, "g1");
    assert_eq!(patch["user"]["performance"]["profile"], json!("dynamic"));
    s.dispose().await;
}

#[tokio::test]
async fn keeps_the_fallback_profiles_without_the_helper_and_switches_to_dynamic_tdp_once_it_is_ready(
) {
    let t = T::new();
    t.dynamic_helper();
    t.w().helper = HelperInstallState::Missing;
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Balanced);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(active(&st), Some("balanced"));
    assert_eq!(helper(&st), Some("missing"));
    s.apply(PowerChoice::Silent, None, None).await.unwrap();
    assert_eq!(act(&s.status()), (Some("silent"), Some("manual")));
    t.w().helper = HelperInstallState::Installed;
    let st = s.refresh().await.unwrap();
    assert_eq!(act(&st), (Some("dynamic"), Some("manual")));
    assert_eq!(helper(&st), Some("ready"));
}

#[tokio::test]
async fn turning_watts_off_puts_a_saved_fallback_profile_in_effect_as_itself_and_on_again_as_dynamic_tdp(
) {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Performance);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    t.set_settings(|p| p.use_watts = false);
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("performance"), Some("default")));
    assert_eq!(helper(&st), Some("none"));
    assert_eq!(t.mode(), WindowsPowerMode::Performance);
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    t.end_session("g2");
    t.settle().await;
    // A game's own (Performance, saved before the helper) and a pick by hand: the same, both ways.
    t.start_session("g1");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("game")));
    assert_eq!(game_profile(&st), Some("dynamic"));
    t.set_settings(|p| p.use_watts = false);
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("performance"), Some("game")));
    assert_eq!(game_profile(&st), Some("performance"));
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    s.apply(PowerChoice::Silent, None, None).await.unwrap();
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("manual")));
    t.set_settings(|p| p.use_watts = false);
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("silent"), Some("manual")));
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("manual")));
}

#[tokio::test]
async fn removing_the_helper_puts_a_fallback_profile_that_ran_as_dynamic_tdp_back_as_itself_installing_it_again_dynamic(
) {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Balanced);
    t.w().mode = WindowsPowerMode::Performance;
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("default")));
    let st = s.remove_helper().await.unwrap();
    assert_eq!(act(&st), (Some("balanced"), Some("default")));
    assert_eq!(helper(&st), Some("missing"));
    assert_eq!(t.mode(), WindowsPowerMode::Balanced);
    let st = s.install_helper().await.unwrap();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    t.end_session("g2");
    t.settle().await;
    // A game's own Silent: back as Silent in the game when the helper goes.
    t.games
        .lock()
        .insert("g2".to_string(), game("g2", Some(PowerProfileId::Silent)));
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("game")));
    assert_eq!(game_profile(&st), Some("dynamic"));
    let st = s.remove_helper().await.unwrap();
    assert_eq!(act(&st), (Some("silent"), Some("game")));
    assert_eq!(game_profile(&st), Some("silent"));
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
}

#[tokio::test]
async fn a_helper_found_outdated_or_gone_by_a_refresh_puts_the_saved_profile_back_as_itself_and_dynamic_once_ready(
) {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    s.apply(PowerChoice::Performance, None, None).await.unwrap();
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("manual")));
    t.set_info("version", json!(1));
    let st = s.refresh().await.unwrap();
    assert_eq!(act(&st), (Some("performance"), Some("manual")));
    assert_eq!(helper(&st), Some("outdated"));
    assert_eq!(t.mode(), WindowsPowerMode::Performance);
    t.dynamic_helper();
    let st = s.refresh().await.unwrap();
    assert_eq!(act(&st), (Some("dynamic"), Some("manual")));
    assert_eq!(helper(&st), Some("ready"));
    // 'dynamic' by hand without the helper is Balanced.
    s.apply(PowerChoice::Dynamic, None, None).await.unwrap();
    t.w().helper = HelperInstallState::Missing;
    let st = s.refresh().await.unwrap();
    assert_eq!(act(&st), (Some("balanced"), Some("manual")));
}

#[tokio::test]
async fn a_helper_that_died_before_a_game_starts_the_games_own_fallback_profile_goes_on_as_itself()
{
    let t = T::new();
    t.dynamic_helper();
    t.games
        .lock()
        .insert("g2".to_string(), game("g2", Some(PowerProfileId::Silent)));
    let s = t.service();
    s.start();
    t.settle().await;
    assert_eq!(s.status().active, None);
    t.w().helper = HelperInstallState::Missing;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("silent"), Some("game")));
    assert_eq!(helper(&st), Some("missing"));
    assert_eq!(t.mode(), WindowsPowerMode::Efficiency);
}

#[tokio::test]
async fn turning_watts_on_switches_a_fallback_profile_to_dynamic_tdp_at_once_no_refresh_needed() {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| {
        p.use_watts = false;
        p.default_profile = PerformanceSettingsDefaultProfile::Performance;
    });
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(active(&st), Some("performance"));
    assert_eq!(helper(&st), Some("none"));
    let before = t.emitted.lock().len();
    t.set_settings(|p| p.use_watts = true);
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
    assert!(!t.emitted.lock()[before..]
        .iter()
        .any(|e| e.active == Some(PowerChoice::Performance)));
}

#[tokio::test]
async fn a_fallback_profile_put_in_effect_again_reads_the_helper_first_one_started_since_runs_it_as_dynamic_tdp(
) {
    let t = T::new();
    t.dynamic_helper();
    t.edit(|p| {
        p.default_profile = PerformanceSettingsDefaultProfile::Performance;
        profile(p, PowerProfileId::Performance, |c| {
            c.watts = Some(30.0);
            c.boost_watts = Some(35.0);
        });
    });
    t.w().helper = HelperInstallState::Missing;
    let s = t.service();
    s.start();
    t.settle().await;
    let st = s.status();
    assert_eq!(st.active, None);
    assert_eq!(helper(&st), Some("missing"));
    // The helper starts behind PlayOut's back; a game's start applies the default.
    t.w().helper = HelperInstallState::Installed;
    t.start_session("g2");
    t.settle().await;
    let st = s.status();
    assert_eq!(act(&st), (Some("dynamic"), Some("default")));
    assert_eq!(helper(&st), Some("ready"));
}

#[tokio::test]
async fn keeps_custom_watts_and_off_when_they_are_picked() {
    let t = T::new();
    t.dynamic_helper();
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("dynamic"), Some("default")));
    let st = s.apply(PowerChoice::Custom, None, None).await.unwrap();
    assert_eq!(act(&st), (Some("custom"), Some("manual")));
    let st = s.apply(NONE, None, None).await.unwrap();
    assert_eq!(st.active, None);
}

// --- performance service: CPU boost overrides and the RivaTuner helper --------------------------------------------

/// The PERFBOOSTMODE values written on AC, in order.
fn boost_writes(t: &T) -> Vec<String> {
    t.powercfg()
        .iter()
        .filter(|a| a[0] == "/setacvalueindex" && a[3] == PERFBOOSTMODE)
        .map(|a| a[4].clone())
        .collect()
}

#[test]
fn applies_a_preset_with_its_boost_override_on_top() {
    let p = default_settings().performance;
    let of = |id: PowerProfileId| p.profiles.get(&id).cloned().expect("a profile");
    let with = |overrides: &[(BoostPresetId, bool)]| {
        let mut changed = p.clone();
        changed.boost_overrides = overrides.iter().copied().collect();
        changed
    };
    assert!(profile_config(&p, PowerProfileId::Balanced).cpu_boost);
    assert_eq!(
        profile_config(
            &with(&[(BoostPresetId::Balanced, false)]),
            PowerProfileId::Balanced
        ),
        PowerProfileConfig {
            cpu_boost: false,
            ..of(PowerProfileId::Balanced)
        }
    );
    // An override equal to the preset's own changes nothing; Custom ignores overrides.
    assert_eq!(
        profile_config(
            &with(&[(BoostPresetId::Silent, false)]),
            PowerProfileId::Silent
        ),
        of(PowerProfileId::Silent)
    );
    assert_eq!(
        profile_config(&with(&[]), PowerProfileId::Custom),
        of(PowerProfileId::Custom)
    );
}

#[tokio::test]
async fn re_applies_the_profile_in_effect_when_its_boost_override_changes_and_only_then() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Balanced);
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g2");
    t.settle().await;
    assert_eq!(boost_writes(&t), ["2"]);
    t.set_settings(|p| {
        p.boost_overrides = [(BoostPresetId::Balanced, false)].into_iter().collect()
    });
    t.settle().await;
    assert_eq!(boost_writes(&t), ["2", "0"]);
    // Another preset's override leaves the one in effect alone.
    t.set_settings(|p| {
        p.boost_overrides = [
            (BoostPresetId::Balanced, false),
            (BoostPresetId::Silent, true),
        ]
        .into_iter()
        .collect()
    });
    t.settle().await;
    assert_eq!(boost_writes(&t), ["2", "0"]);
    t.set_settings(|p| p.boost_overrides.clear());
    t.settle().await;
    assert_eq!(boost_writes(&t), ["2", "0", "2"]);
}

#[tokio::test]
async fn offers_the_rivatuner_operations_only_from_a_ready_helper_at_protocol_3() {
    let t = T::new();
    t.set_info("version", json!(2));
    let s = t.service();
    s.start();
    t.settle().await;
    assert!(s.rtss_helper().await.is_none());
    // Asked again only after a while.
    t.set_info("version", json!(3));
    let infos = t.infos();
    assert!(s.rtss_helper().await.is_none());
    assert_eq!(t.infos(), infos);
    t.w().now += RTSS_HELPER_RECHECK_MS;
    let h = s.rtss_helper().await.expect("the RivaTuner operations");
    h.rtss_limit("Game.exe", 60).await.unwrap();
    h.rtss_self("PlayOut.exe").await.unwrap();
    h.rtss_restore().await.unwrap();
    for call in [
        "rtssLimit Game.exe 60",
        "rtssSelf PlayOut.exe",
        "rtssRestore",
    ] {
        assert!(t.calls().contains(&call.to_string()));
    }
}

#[tokio::test]
async fn keeps_the_rivatuner_operations_with_watts_off_when_a_profile_change_reads_the_helper_without_asking_it(
) {
    let t = T::new();
    t.edit(|p| p.use_watts = false);
    t.set_info("version", json!(3));
    let s = t.service();
    s.start();
    t.settle().await;
    assert!(s.rtss_helper().await.is_some());
    // A game starts: its profile goes on, and with watts off the helper is only checked for being installed.
    let infos = t.infos();
    t.start_session("g1");
    t.settle().await;
    assert_eq!(t.infos(), infos);
    assert!(s.rtss_helper().await.is_some());
    // A helper that is removed is no longer offered.
    t.w().helper = HelperInstallState::Missing;
    t.end_session("g1");
    t.settle().await;
    // Settings reads the helper again (the game's end itself asks it nothing).
    s.refresh().await.unwrap();
    assert!(s.rtss_helper().await.is_none());
}

#[tokio::test]
async fn has_no_rivatuner_operations_without_a_helper_method() {
    let t = T::new();
    t.w().caption = "AMD64 Family 25 Model 33 Stepping 0".to_string();
    t.set_info("version", json!(3));
    let s = t.service();
    s.start();
    t.settle().await;
    assert!(s.rtss_helper().await.is_none());
    assert!(s.memory_helper().await.is_none());
    assert_eq!(s.memory_tier(), MemorySystemTier::Unavailable);
}

#[tokio::test]
async fn offers_the_memory_cleanup_only_from_a_ready_helper_at_protocol_4() {
    let t = T::new();
    t.set_info("version", json!(3));
    let s = t.service();
    // Before the PC is read: nothing to offer yet, and nothing claimed about the PC either.
    assert_eq!(s.memory_tier(), MemorySystemTier::Unknown);
    s.start();
    t.settle().await;
    // An older helper still does the RivaTuner work, but not the memory cleanup.
    assert!(s.rtss_helper().await.is_some());
    assert!(s.memory_helper().await.is_none());
    assert_eq!(s.memory_tier(), MemorySystemTier::Outdated);
    t.set_info("version", json!(4));
    t.w().now += RTSS_HELPER_RECHECK_MS;
    let h = s.memory_helper().await.expect("the memory cleanup");
    assert_eq!(s.memory_tier(), MemorySystemTier::Ready);
    h.memory_trim(
        &[1234, 5678],
        &MemoryTrimOptions {
            shell: true,
            purge_below_mb: 2048.0,
            created_before: 1,
        },
        None,
    )
    .await
    .unwrap();
    assert!(t
        .calls()
        .contains(&"memoryTrim 1234,5678 true 2048".to_string()));
}

#[tokio::test]
async fn says_whether_the_helper_is_missing_or_needs_an_update_for_the_memory_cleanup() {
    let t = T::new();
    t.w().helper = HelperInstallState::Missing;
    let s = t.service();
    s.start();
    t.settle().await;
    assert!(s.memory_helper().await.is_none());
    assert_eq!(s.memory_tier(), MemorySystemTier::Missing);
    t.w().helper = HelperInstallState::Outdated;
    s.refresh().await.unwrap();
    assert_eq!(s.memory_tier(), MemorySystemTier::Outdated);
}

#[tokio::test]
async fn tells_an_installed_helper_that_does_not_answer_from_a_missing_one() {
    let t = T::new();
    t.w().info_fails = 1000;
    let s = t.service();
    s.start();
    t.settle().await;
    // Settings › System reads the helper when it opens.
    s.refresh().await.unwrap();
    assert_eq!(s.status().watts.state, WattsBackendStatusState::Error);
    assert!(s.memory_helper().await.is_none());
    // Settings then offers Remove, not Install: the hint must not say "install it".
    assert_eq!(s.memory_tier(), MemorySystemTier::NotAnswering);
}

// --- added by the port (no TypeScript counterpart) -----------------------------------------------------------------

/// Events can come from a thread outside the runtime here; the work they queue still runs.
#[tokio::test]
async fn a_session_event_from_a_thread_outside_the_runtime_still_puts_the_profile_in_effect() {
    let t = T::new();
    t.edit(|p| p.default_profile = PerformanceSettingsDefaultProfile::Silent);
    let s = t.service();
    s.start();
    t.settle().await;
    std::thread::scope(|scope| {
        let events = t.events.lock().clone();
        scope.spawn(move || {
            events.emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
                game_id: "g2".to_string(),
                started_at: "2026-11-12T10:00:00Z".to_string(),
            }));
        });
    });
    t.settle().await;
    assert_eq!(act(&s.status()), (Some("silent"), Some("default")));
}

/// TS `if (target)`: an empty id names no game.
#[tokio::test]
async fn an_empty_game_id_saves_nothing() {
    let t = T::new();
    let s = t.service();
    s.start();
    t.settle().await;
    let st = s
        .apply(PowerChoice::Silent, Some(Some("")), None)
        .await
        .unwrap();
    assert!(t.updates().is_empty());
    assert_eq!(act(&st), OFF);
}

// Port-only: what a newer PlayOut keeps beside a game's profile stays when the profile changes.
#[tokio::test]
async fn a_new_profile_keeps_the_fields_of_the_games_own_it_does_not_know() {
    let t = T::new();
    t.games.lock().insert(
        "g9".to_string(),
        game_with(
            "g9",
            json!({ "performance": { "profile": "performance", "fanCurve": [30, 60] } }),
        ),
    );
    let s = t.service();
    s.start();
    t.settle().await;
    t.start_session("g9");
    t.settle().await;
    s.apply(PowerChoice::Silent, Some(Some("g9")), None)
        .await
        .unwrap();
    assert_eq!(
        t.updates().last(),
        Some(&(
            "g9".to_string(),
            json!({ "user": { "performance": { "profile": "silent", "fanCurve": [30, 60] } } })
        ))
    );
}
