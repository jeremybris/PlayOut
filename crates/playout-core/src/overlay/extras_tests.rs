use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::overlay::{
    DisplayMode, DisplayStatus, DynamicTdpStatus, DynamicTdpStatusState, OverlayState,
    PerformanceStatus, PerformanceStatusSource, PowerChoice, PowerHelperState, PowerProfileId,
    WattsBackendStatus, WattsBackendStatusState,
};
use playout_shared::overlay_extras::{
    AutoHdrStatus, BoostPresetId, CpuBoostStatus, LiveStats, LiveStatsFpsSource,
    OverlayExtrasStatus, PerfOverlayLevel, PerfOverlayStatus, RtssStatus, RtssStatusState,
};
use playout_shared::types::{
    PerfSample, PlayOutEvent, PlayOutEventName, SessionEndedPayload, SessionStartedPayload,
    Settings, SettingsPatch, SystemStatus, SystemStatusBattery, SystemStatusBluetooth,
    SystemStatusNetwork, SystemStatusNetworkKind,
};

use super::auto_hdr::AutoHdr;
use super::extras::{
    auto_hdr_note, clash_text, create_overlay_extras, not_on_this_pc, not_verified,
    playout_games_only, rtss_tiles_offered, winhanced_running, OverlayExtras, OverlayExtrasDeps,
    OverlayExtrasLauncher, OverlayExtrasPerformance, OverlayExtrasRtss, OverlayExtrasSettings,
    OverlayExtrasSystem, TimerFn, HOOK_RETRY_MS, HOOK_WAIT_MS, HOOK_WATCH_MS, LEFTOVER_RETRY_MS,
    OSD_RELEASE_RETRY_MS, OSD_TICK_MS,
};
use super::game_extras_store::{AutoHdrRecord, GameExtras, GameExtrasStore};
use crate::events::EventBus;
use crate::launcher::types::{GameProcess, RunningGame};
use crate::logger::Logger;
use crate::native_host::native_ops::HdrState;
use crate::rtss::service::GameFps;
use crate::system::power::{CommandResult, CommandRunner};
use crate::util::object::deep_merge_typed;

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

struct World {
    settings: Settings,
    listeners: Vec<(u64, SettingsListener)>,
    next_listener: u64,
    running: Option<RunningGame>,
    procs: Vec<GameProcess>,
    overlay: OverlayState,
    perf: PerformanceStatus,
    /// The power helper's RivaTuner operations are there.
    helper: bool,
    refreshes: u32,
    rtss: RtssStatus,
    hooked: Option<String>,
    /// (fps, frame time in ms) of the game.
    game_fps: Option<(f64, Option<f64>)>,
    limits: Vec<(String, i64)>,
    limit_fails: bool,
    self_excluded: Vec<String>,
    osd: Vec<String>,
    osd_releases: u32,
    /// What osd_release answers (false: the slot is still held).
    osd_release_ok: bool,
    restores: u32,
    synced: IndexMap<String, String>,
    on: IndexMap<String, String>,
    auto_hdr_record: AutoHdrRecord,
    hz: f64,
    /// Windows HDR of the display: (supported, enabled).
    hdr: Option<(bool, bool)>,
    auto_hdr: Option<bool>,
    auto_hdr_writes: Vec<bool>,
    store: IndexMap<String, GameExtras>,
    tasklist: String,
    timers: IndexMap<u64, (TimerFn, u64)>,
    next_timer: u64,
    now: i64,
    emitted: Vec<OverlayExtrasStatus>,
}

type W = Arc<Mutex<World>>;

fn watts(state: WattsBackendStatusState) -> WattsBackendStatus {
    WattsBackendStatus {
        state,
        method: None,
        cpu: None,
        min_watts: None,
        max_watts: None,
        current_watts: None,
        helper_version: None,
        message: None,
    }
}

fn perf_status() -> PerformanceStatus {
    PerformanceStatus {
        active: Some(PowerChoice::Balanced),
        source: Some(PerformanceStatusSource::Default),
        game_id: None,
        game_profile: None,
        game_target_fps: None,
        watts: WattsBackendStatus {
            method: Some("intel-msr".to_string()),
            current_watts: Some(14.6),
            helper_version: Some(3),
            ..watts(WattsBackendStatusState::Ready)
        },
        helper: Some(PowerHelperState::Ready),
        dynamic: None,
        error: None,
    }
}

fn perf_with(change: impl FnOnce(&mut PerformanceStatus)) -> PerformanceStatus {
    let mut status = perf_status();
    change(&mut status);
    status
}

fn make_world() -> W {
    Arc::new(Mutex::new(World {
        settings: default_settings(),
        listeners: Vec::new(),
        next_listener: 1,
        running: None,
        procs: Vec::new(),
        overlay: OverlayState {
            open: false,
            game_id: None,
            program: None,
            paused: None,
            ingame: None,
        },
        perf: perf_status(),
        helper: true,
        refreshes: 0,
        rtss: rtss(RtssStatusState::Running, Some("7.3.7")),
        hooked: None,
        game_fps: None,
        limits: Vec::new(),
        limit_fails: false,
        self_excluded: Vec::new(),
        osd: Vec::new(),
        osd_releases: 0,
        osd_release_ok: true,
        restores: 0,
        synced: IndexMap::new(),
        on: IndexMap::new(),
        auto_hdr_record: AutoHdrRecord::default(),
        hz: 120.0,
        hdr: Some((true, true)),
        auto_hdr: Some(true),
        auto_hdr_writes: Vec::new(),
        store: IndexMap::new(),
        tasklist: "\"explorer.exe\",\"1234\",\"Console\",\"1\",\"100 K\"\r\n".to_string(),
        timers: IndexMap::new(),
        next_timer: 1,
        now: 1_000_000,
        emitted: Vec::new(),
    }))
}

fn rtss(state: RtssStatusState, version: Option<&str>) -> RtssStatus {
    RtssStatus {
        state,
        version: version.map(str::to_string),
    }
}

/// Tell the settings' listeners (outside the world's lock: a listener reads the world).
fn notify(w: &W) {
    let (settings, listeners) = {
        let world = w.lock();
        let listeners: Vec<SettingsListener> =
            world.listeners.iter().map(|(_, l)| l.clone()).collect();
        (world.settings.clone(), listeners)
    };
    for listener in listeners {
        listener(&settings);
    }
}

struct FakeSettings(W);

impl OverlayExtrasSettings for FakeSettings {
    fn get(&self) -> Settings {
        self.0.lock().settings.clone()
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        {
            let mut world = self.0.lock();
            let patch = serde_json::to_value(&patch).expect("a patch as JSON");
            world.settings = deep_merge_typed(&world.settings, &patch).expect("merged settings");
        }
        notify(&self.0);
        self.get()
    }

    fn mutate(&self, mutator: Box<dyn FnOnce(&mut Settings) + Send>) -> Option<Settings> {
        {
            let mut world = self.0.lock();
            let mut next = world.settings.clone();
            mutator(&mut next);
            world.settings = next;
        }
        notify(&self.0);
        Some(self.get())
    }

    fn on_change(&self, listener: SettingsListener) -> Unsubscribe {
        let id = {
            let mut world = self.0.lock();
            let id = world.next_listener;
            world.next_listener += 1;
            world.listeners.push((id, listener));
            id
        };
        let w = self.0.clone();
        Box::new(move || w.lock().listeners.retain(|(other, _)| *other != id))
    }
}

struct FakeLauncher(W);

#[async_trait]
impl OverlayExtrasLauncher for FakeLauncher {
    fn running(&self) -> Option<RunningGame> {
        self.0.lock().running.clone()
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(self.0.lock().procs.clone())
    }
}

struct FakePerformance(W);

#[async_trait]
impl OverlayExtrasPerformance for FakePerformance {
    fn status(&self) -> PerformanceStatus {
        self.0.lock().perf.clone()
    }

    async fn rtss_helper(&self) -> anyhow::Result<bool> {
        Ok(self.0.lock().helper)
    }

    async fn refresh(&self) -> anyhow::Result<PerformanceStatus> {
        let mut world = self.0.lock();
        world.refreshes += 1;
        Ok(world.perf.clone())
    }
}

struct FakeRtss(W);

#[async_trait]
impl OverlayExtrasRtss for FakeRtss {
    async fn status(&self, _fresh: bool) -> anyhow::Result<RtssStatus> {
        Ok(self.0.lock().rtss.clone())
    }

    async fn game_fps(&self, _pids: &[u32]) -> anyhow::Result<Option<GameFps>> {
        Ok(self.0.lock().game_fps.map(|(fps, frame_time_ms)| GameFps {
            fps,
            frame_time_ms,
            pid: 4242,
            exe: "Game.exe".to_string(),
        }))
    }

    async fn hooked_exe(&self, _pids: &[u32]) -> anyhow::Result<Option<String>> {
        Ok(self.0.lock().hooked.clone())
    }

    async fn set_frame_limit(&self, exe: &str, fps: i64) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        if world.limit_fails {
            anyhow::bail!("helper said no");
        }
        world.limits.push((exe.to_string(), fps));
        Ok(())
    }

    async fn exclude_self(&self, exe: &str) -> anyhow::Result<()> {
        self.0.lock().self_excluded.push(exe.to_string());
        Ok(())
    }

    async fn restore_all(&self) -> anyhow::Result<i64> {
        let mut world = self.0.lock();
        if world.limit_fails {
            anyhow::bail!("helper said no");
        }
        world.restores += 1;
        Ok(2)
    }

    async fn osd_write(&self, text: &str) -> anyhow::Result<bool> {
        let mut world = self.0.lock();
        world.osd.push(text.to_string());
        Ok(world.rtss.state == RtssStatusState::Running)
    }

    async fn osd_release(&self) -> anyhow::Result<bool> {
        let mut world = self.0.lock();
        world.osd_releases += 1;
        Ok(world.osd_release_ok)
    }

    async fn dispose(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct FakeStore(W);

#[async_trait]
impl GameExtrasStore for FakeStore {
    fn get(&self, key: &str) -> Option<GameExtras> {
        self.0.lock().store.get(key).cloned()
    }

    async fn set(&self, key: &str, value: Option<GameExtras>) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        match value {
            Some(value) => {
                world.store.insert(key.to_string(), value);
            }
            None => {
                world.store.shift_remove(key);
            }
        }
        Ok(())
    }

    fn get_synced(&self, key: &str) -> Option<String> {
        self.0.lock().synced.get(key).cloned()
    }

    async fn set_synced(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        match exe.filter(|exe| !exe.is_empty()) {
            Some(exe) => {
                world.synced.insert(key.to_string(), exe.to_string());
            }
            None => {
                world.synced.shift_remove(key);
            }
        }
        Ok(())
    }

    fn all_synced(&self) -> Vec<(String, String)> {
        let world = self.0.lock();
        world
            .synced
            .iter()
            .map(|(k, exe)| (k.clone(), exe.clone()))
            .collect()
    }

    fn get_on(&self, key: &str) -> Option<String> {
        self.0.lock().on.get(key).cloned()
    }

    async fn set_on(&self, key: &str, exe: Option<&str>) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        match exe.filter(|exe| !exe.is_empty()) {
            Some(exe) => {
                world.on.insert(key.to_string(), exe.to_string());
            }
            None => {
                world.on.shift_remove(key);
            }
        }
        Ok(())
    }

    fn all_on(&self) -> Vec<(String, String)> {
        let world = self.0.lock();
        world
            .on
            .iter()
            .map(|(k, exe)| (k.clone(), exe.clone()))
            .collect()
    }

    fn auto_hdr(&self) -> AutoHdrRecord {
        self.0.lock().auto_hdr_record.clone()
    }

    async fn set_auto_hdr(&self, record: AutoHdrRecord) -> anyhow::Result<()> {
        self.0.lock().auto_hdr_record = record;
        Ok(())
    }

    async fn clear(&self) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        world.store.clear();
        world.synced.clear();
        world.on.clear();
        Ok(())
    }
}

struct FakeAutoHdr(W);

#[async_trait]
impl AutoHdr for FakeAutoHdr {
    async fn read(&self) -> anyhow::Result<Option<bool>> {
        Ok(self.0.lock().auto_hdr)
    }

    async fn write(&self, on: bool) -> anyhow::Result<()> {
        let mut world = self.0.lock();
        world.auto_hdr_writes.push(on);
        world.auto_hdr = Some(on);
        Ok(())
    }
}

struct FakeSystem;

#[async_trait]
impl OverlayExtrasSystem for FakeSystem {
    async fn perf(&self) -> anyhow::Result<PerfSample> {
        Ok(PerfSample {
            cpu_percent: Some(35.0),
            gpu_percent: Some(80.0),
            memory_used_mb: Some(6200.0),
            memory_total_mb: Some(10000.0),
            updated_at: String::new(),
        })
    }

    async fn status(&self) -> anyhow::Result<SystemStatus> {
        Ok(SystemStatus {
            battery: Some(SystemStatusBattery {
                present: true,
                percent: 80.0,
                charging: false,
            }),
            network: SystemStatusNetwork {
                connected: true,
                kind: SystemStatusNetworkKind::Wifi,
                ssid: None,
                signal: None,
            },
            bluetooth: SystemStatusBluetooth {
                available: true,
                on: true,
            },
            volume: None,
            brightness: None,
            power_mode: None,
            updated_at: String::new(),
        })
    }
}

/// `create(selfExe = 'PlayOut.exe', rtssTiles = true, osdTile = rtssTiles)`.
fn create_with(
    w: &W,
    events: &EventBus,
    self_exe: Option<&str>,
    rtss_tiles: bool,
    osd_tile: bool,
) -> OverlayExtras {
    let run: CommandRunner = {
        let w = w.clone();
        Arc::new(
            move |_file: &str,
                  _args: &[String],
                  _timeout_ms: u64|
                  -> BoxFuture<'static, CommandResult> {
                let stdout = w.lock().tasklist.clone();
                Box::pin(async move {
                    CommandResult {
                        code: 0,
                        stdout,
                        stderr: String::new(),
                    }
                })
            },
        )
    };
    create_overlay_extras(OverlayExtrasDeps {
        settings: Arc::new(FakeSettings(w.clone())),
        events: events.clone(),
        log: Logger::silent(),
        launcher: Arc::new(FakeLauncher(w.clone())),
        overlay: {
            let w = w.clone();
            Arc::new(move || w.lock().overlay.clone())
        },
        performance: Arc::new(FakePerformance(w.clone())),
        rtss: Arc::new(FakeRtss(w.clone())),
        display: {
            let w = w.clone();
            Arc::new(move || {
                let hz = w.lock().hz;
                Box::pin(async move {
                    Ok(Some(DisplayStatus {
                        name: "\\\\.\\DISPLAY1".to_string(),
                        current: DisplayMode {
                            width: 1920,
                            height: 1200,
                            hz,
                        },
                        modes: Vec::new(),
                    }))
                })
            })
        },
        hdr_state: {
            let w = w.clone();
            Arc::new(move |_device: String| {
                let hdr = w.lock().hdr;
                Box::pin(
                    async move { hdr.map(|(supported, enabled)| HdrState { supported, enabled }) },
                )
            })
        },
        auto_hdr: Arc::new(FakeAutoHdr(w.clone())),
        store: Arc::new(FakeStore(w.clone())),
        system: Arc::new(FakeSystem),
        self_exe: self_exe.map(str::to_string),
        rtss_tiles: Some(rtss_tiles),
        osd_tile: Some(osd_tile),
        run: Some(run),
        set_interval: Some({
            let w = w.clone();
            Arc::new(move |f: TimerFn, ms: u64| {
                let mut world = w.lock();
                let id = world.next_timer;
                world.next_timer += 1;
                world.timers.insert(id, (f, ms));
                id
            })
        }),
        clear_interval: Some({
            let w = w.clone();
            Arc::new(move |id: u64| {
                w.lock().timers.shift_remove(&id);
            })
        }),
        now: Some({
            let w = w.clone();
            Arc::new(move || w.lock().now)
        }),
    })
}

fn create(w: &W, events: &EventBus) -> OverlayExtras {
    create_with(w, events, Some("PlayOut.exe"), true, true)
}

/// The world and the bus of a test (TS `beforeEach`).
fn setup() -> (W, EventBus) {
    let w = make_world();
    let events = EventBus::default();
    {
        let w = w.clone();
        // Kept for the life of the bus.
        let _ = events.on(PlayOutEventName::OverlayExtras, move |event| {
            if let PlayOutEvent::OverlayExtras(status) = event {
                w.lock().emitted.push(status.clone());
            }
        });
    }
    (w, events)
}

/// Lets everything that was started run until it waits for something from outside.
async fn settle() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

/// Runs the timers of one interval `n` times (the clock moves on by it each time).
async fn fire(w: &W, ms: u64, n: u64) {
    for _ in 0..n {
        let due: Vec<TimerFn> = {
            let mut world = w.lock();
            world.now += ms as i64;
            world
                .timers
                .values()
                .filter(|(_, every)| *every == ms)
                .map(|(f, _)| f.clone())
                .collect()
        };
        for f in due {
            f();
        }
        settle().await;
    }
}

fn timers_of(w: &W, ms: u64) -> usize {
    w.lock()
        .timers
        .values()
        .filter(|(_, every)| *every == ms)
        .count()
}

fn running(game_id: &str, pid: u32) -> Option<RunningGame> {
    Some(RunningGame {
        game_id: game_id.to_string(),
        pid: Some(pid),
        ..RunningGame::default()
    })
}

fn procs(list: &[(u32, &str)]) -> Vec<GameProcess> {
    list.iter()
        .map(|(pid, name)| GameProcess {
            pid: *pid,
            name: name.to_string(),
        })
        .collect()
}

fn start_game_as(w: &W, events: &EventBus, game_id: &str, pid: u32, name: &str) {
    {
        let mut world = w.lock();
        world.running = running(game_id, pid);
        world.procs = procs(&[(pid, name)]);
    }
    events.emit(PlayOutEvent::SessionStarted(SessionStartedPayload {
        game_id: game_id.to_string(),
        started_at: "2026-11-14T10:00:00Z".to_string(),
    }));
}

fn start_game(w: &W, events: &EventBus) {
    start_game_as(w, events, "g1", 4242, "Game.exe");
}

fn end_game(w: &W, events: &EventBus) {
    {
        let mut world = w.lock();
        world.running = None;
        world.procs = Vec::new();
    }
    events.emit(PlayOutEvent::SessionEnded(SessionEndedPayload {
        game_id: "g1".to_string(),
        started_at: "2026-11-14T10:00:00Z".to_string(),
        ended_at: "2026-11-14T11:00:00Z".to_string(),
        minutes: 60,
    }));
}

fn extras_of(frame_limit: i64, exe: &str) -> GameExtras {
    GameExtras {
        frame_limit,
        exe: exe.to_string(),
    }
}

fn store_set(w: &W, key: &str, frame_limit: i64, exe: &str) {
    w.lock()
        .store
        .insert(key.to_string(), extras_of(frame_limit, exe));
}

fn limits(w: &W) -> Vec<(String, i64)> {
    w.lock().limits.clone()
}

fn lim(list: &[(&str, i64)]) -> Vec<(String, i64)> {
    list.iter()
        .map(|(exe, fps)| (exe.to_string(), *fps))
        .collect()
}

fn last_limit(w: &W) -> Option<(String, i64)> {
    w.lock().limits.last().cloned()
}

fn one(exe: &str, fps: i64) -> Option<(String, i64)> {
    Some((exe.to_string(), fps))
}

fn overlay_over(w: &W, program: &str) {
    let mut world = w.lock();
    world.overlay.open = true;
    world.overlay.program = Some(program.to_string());
}

fn error_text<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => err.to_string(),
    }
}

// --- overlay extras: availability ------------------------------------------------------------------------------------

#[tokio::test]
async fn says_why_the_frame_limit_cannot_be_set_in_order() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    w.lock().rtss = rtss(RtssStatusState::Missing, None);
    let s = extras.status().await;
    assert!(!s.frame_limit.available);
    assert_eq!(
        s.frame_limit.reason.as_deref(),
        Some("Needs RivaTuner Statistics Server")
    );
    w.lock().rtss = rtss(RtssStatusState::Stopped, None);
    assert_eq!(
        extras.status().await.frame_limit.reason.as_deref(),
        Some("RivaTuner Statistics Server is not running")
    );
    {
        let mut world = w.lock();
        world.rtss = rtss(RtssStatusState::Running, None);
        world.helper = false;
    }
    // Outside games: nothing to limit, and the power helper is not asked.
    assert_eq!(
        extras.status().await.frame_limit.reason.as_deref(),
        Some("Start a game first")
    );
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "launcher")]);
        world.perf = perf_with(|p| {
            p.helper = Some(PowerHelperState::Outdated);
            p.watts = watts(WattsBackendStatusState::NotInstalled);
        });
    }
    assert_eq!(
        extras.status().await.frame_limit.reason.as_deref(),
        Some("Update the power helper in Settings › System")
    );
    w.lock().perf = perf_with(|p| {
        p.helper = Some(PowerHelperState::Missing);
        p.watts = watts(WattsBackendStatusState::NotInstalled);
    });
    assert_eq!(
        extras.status().await.frame_limit.reason.as_deref(),
        Some("Needs the power helper (Settings › System)")
    );
    // No helper method, or ASUS firmware watts: Settings offers no helper to install.
    w.lock().perf = perf_with(|p| {
        p.helper = Some(PowerHelperState::None);
        p.watts = watts(WattsBackendStatusState::Unsupported);
    });
    assert_eq!(
        extras.status().await.frame_limit.reason,
        Some(not_on_this_pc())
    );
    w.lock().perf = perf_with(|p| {
        p.helper = Some(PowerHelperState::None);
        p.watts = WattsBackendStatus {
            method: Some("asus-wmi".to_string()),
            ..watts(WattsBackendStatusState::Ready)
        };
    });
    assert_eq!(extras.status().await.sync.reason, Some(not_on_this_pc()));
    {
        let mut world = w.lock();
        world.perf = perf_status();
        world.helper = true;
        // A game whose exe is not known yet.
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "launcher")]);
    }
    assert_eq!(
        extras.status().await.frame_limit.reason.as_deref(),
        Some("Waiting for the game to start")
    );
    {
        let mut world = w.lock();
        world.procs = procs(&[(10, "Game.exe")]);
        world.now += 5_000; // the processes are listed again after 5 s
    }
    let s = extras.status().await;
    assert!(s.frame_limit.available);
    assert_eq!(s.frame_limit.exe.as_deref(), Some("Game.exe"));
    assert_eq!(s.frame_limit.game_id.as_deref(), Some("g1"));
    assert_eq!(s.frame_limit.fps, 0);
    assert_eq!(s.frame_limit.options, vec![0, 30, 40, 45, 60, 72, 90, 120]);
    assert_eq!(s.rtss, rtss(RtssStatusState::Running, None));
    extras.dispose().await;
}

#[tokio::test]
async fn lets_sync_be_turned_on_before_a_game_runs_and_the_overlay_needs_rtss_only() {
    // (it applies in the next one)
    let (w, events) = setup();
    let extras = create(&w, &events);
    let s = extras.status().await;
    assert!(!s.sync.enabled);
    assert!(!s.sync.available);
    assert_eq!(s.sync.reason.as_deref(), Some("Start a game first"));
    assert_eq!(
        s.perf_overlay,
        PerfOverlayStatus {
            level: PerfOverlayLevel::Off,
            available: true,
            reason: None,
            drawing: false
        }
    );
    assert!(extras.set_sync(true).await.unwrap().sync.enabled);
    assert_eq!(limits(&w), lim(&[]));
    w.lock().rtss = rtss(RtssStatusState::Stopped, None);
    let s = extras.status().await;
    assert!(!s.perf_overlay.available);
    assert_eq!(
        s.perf_overlay.reason.as_deref(),
        Some("RivaTuner Statistics Server is not running")
    );
    extras.dispose().await;
}

#[tokio::test]
async fn notes_winhanced() {
    assert!(winhanced_running(
        "\"Winhanced.exe\",\"1\",\"Console\",\"1\",\"1 K\"\r\n"
    ));
    assert!(winhanced_running(
        "\"WHService.exe\",\"1\",\"Services\",\"0\",\"1 K\"\r\n"
    ));
    assert!(!winhanced_running(
        "\"explorer.exe\",\"1\",\"Console\",\"1\",\"1 K\"\r\n"
    ));
    let (w, events) = setup();
    w.lock()
        .tasklist
        .push_str("\"WHService.exe\",\"77\",\"Services\",\"0\",\"9 K\"\r\n");
    let extras = create(&w, &events);
    assert_eq!(extras.status().await.clash, Some(clash_text()));
    extras.dispose().await;
}

// --- overlay extras: frame limit -------------------------------------------------------------------------------------

#[tokio::test]
async fn writes_the_hooked_exes_profile_and_remembers_the_pick_for_the_game() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Launcher.exe"), (11, "Game-Win64.exe")]);
        world.hooked = Some("Game-Win64.exe".to_string());
    }
    let s = extras.set_frame_limit(60).await.unwrap();
    assert_eq!(limits(&w), lim(&[("Game-Win64.exe", 60)]));
    assert_eq!(
        w.lock().store.get("g1"),
        Some(&extras_of(60, "Game-Win64.exe"))
    );
    assert_eq!(s.frame_limit.fps, 60);
    assert_eq!(s.frame_limit.chosen, 60);
    assert_eq!(s.frame_limit.exe.as_deref(), Some("Game-Win64.exe"));
    assert_eq!(w.lock().emitted.last().map(|s| s.frame_limit.fps), Some(60));
    // ∞ puts back what was there and forgets the pick.
    extras.set_frame_limit(0).await.unwrap();
    assert_eq!(last_limit(&w), one("Game-Win64.exe", 0));
    assert!(!w.lock().store.contains_key("g1"));
    extras.dispose().await;
}

#[tokio::test]
async fn uses_the_stored_exe_before_the_hook_and_the_process_name_last_nothing_without_a_game() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
    }
    store_set(&w, "g1", 45, "Real.exe");
    let s = extras.status().await;
    assert_eq!(s.frame_limit.exe.as_deref(), Some("Real.exe"));
    assert_eq!(s.frame_limit.fps, 45);
    w.lock().store.clear();
    assert_eq!(
        extras.status().await.frame_limit.exe.as_deref(),
        Some("Game.exe")
    );
    // A program the overlay was over without a PlayOut game (it no longer opens then) is never limited.
    w.lock().running = None;
    overlay_over(&w, "Other.exe");
    assert!(error_text(extras.set_frame_limit(30).await).contains("Start a game first"));
    assert_eq!(limits(&w), lim(&[]));
    assert_eq!(w.lock().store.len(), 0);
    extras.dispose().await;
}

#[tokio::test]
async fn takes_the_limit_off_the_old_exe_when_the_games_exe_changed() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
        world.hooked = Some("New.exe".to_string());
    }
    store_set(&w, "g1", 45, "Old.exe");
    extras.set_frame_limit(72).await.unwrap();
    assert_eq!(limits(&w), lim(&[("Old.exe", 0), ("New.exe", 72)]));
    assert_eq!(w.lock().store.get("g1"), Some(&extras_of(72, "New.exe")));
    extras.dispose().await;
}

#[tokio::test]
async fn rejects_bad_values_and_an_unavailable_limit_without_writing() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    // PORT-NOTE: TS also refused 60.5; a limit is a whole number by its type here, so a negative one stands in.
    assert!(extras.set_frame_limit(-1).await.is_err());
    assert!(extras.set_frame_limit(1001).await.is_err());
    assert!(error_text(extras.set_frame_limit(60).await).contains("Start a game first"));
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
        world.rtss = rtss(RtssStatusState::Stopped, None);
    }
    assert!(error_text(extras.set_frame_limit(60).await).contains("not running"));
    assert_eq!(limits(&w), lim(&[]));
    {
        let mut world = w.lock();
        world.rtss = rtss(RtssStatusState::Running, None);
        world.limit_fails = true;
    }
    assert!(error_text(extras.set_frame_limit(60).await).contains("helper said no"));
    assert!(!w.lock().store.contains_key("g1"));
    extras.dispose().await;
}

// --- overlay extras: sync FPS + refresh ------------------------------------------------------------------------------

#[tokio::test]
async fn follows_the_display_turns_off_on_an_explicit_pick_and_puts_the_games_choice_back_when_off()
{
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
        world.hooked = Some("Game.exe".to_string());
    }
    store_set(&w, "g1", 45, "Game.exe");
    let s = extras.set_sync(true).await.unwrap();
    assert!(w.lock().settings.performance.sync_fps_to_refresh);
    assert_eq!(limits(&w), lim(&[("Game.exe", 120)]));
    assert_eq!(s.frame_limit.fps, 120);
    assert_eq!(s.frame_limit.chosen, 45);
    assert!(s.sync.enabled);
    assert_eq!(s.sync.hz, Some(120));
    // The refresh rate changed from the overlay.
    w.lock().hz = 60.0;
    extras.display_changed().await;
    assert_eq!(last_limit(&w), one("Game.exe", 60));
    // The game's own choice was never overwritten; turning sync off puts it back.
    assert_eq!(w.lock().store.get("g1").map(|e| e.frame_limit), Some(45));
    assert!(!extras.set_sync(false).await.unwrap().sync.enabled);
    assert_eq!(last_limit(&w), one("Game.exe", 45));
    // An explicit pick turns sync off and sticks.
    extras.set_sync(true).await.unwrap();
    let s = extras.set_frame_limit(90).await.unwrap();
    assert!(!w.lock().settings.performance.sync_fps_to_refresh);
    assert_eq!(last_limit(&w), one("Game.exe", 90));
    settle().await;
    assert_eq!(last_limit(&w), one("Game.exe", 90));
    assert_eq!(s.frame_limit.fps, 90);
    assert_eq!(s.frame_limit.chosen, 90);
    extras.dispose().await;
}

#[tokio::test]
async fn does_not_re_apply_after_a_display_change_while_off() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
    }
    extras.display_changed().await;
    assert_eq!(limits(&w), lim(&[]));
    extras.dispose().await;
}

// --- overlay extras: sync records ------------------------------------------------------------------------------------

#[tokio::test]
async fn never_limits_a_program_playout_did_not_start_nor_the_desktop_or_a_launcher() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    overlay_over(&w, "chrome.exe");
    extras.set_sync(true).await.unwrap();
    w.lock().hz = 60.0;
    extras.display_changed().await;
    assert_eq!(limits(&w), lim(&[]));
    assert_eq!(w.lock().synced.len(), 0);
    for program in [
        "chrome.exe",
        "explorer.exe",
        "steamwebhelper.exe",
        "PlayOut.exe",
    ] {
        overlay_over(&w, program);
        let st = extras.status().await;
        assert!(!st.frame_limit.available);
        assert_eq!(st.frame_limit.reason.as_deref(), Some("Start a game first"));
        assert!(error_text(extras.set_frame_limit(60).await).contains("Start a game first"));
    }
    assert_eq!(limits(&w), lim(&[]));
    extras.dispose().await;
}

#[tokio::test]
async fn takes_the_limits_off_when_the_game_ends_and_what_a_crash_left_on_at_the_next_start() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    w.lock().limits.clear();
    extras.set_sync(true).await.unwrap();
    assert_eq!(limits(&w), lim(&[("Game.exe", 120)]));
    assert_eq!(
        w.lock().synced.get("g1").map(String::as_str),
        Some("Game.exe")
    );
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    // The game exits: its limit comes off, so the game started outside PlayOut runs without it.
    end_game(&w, &events);
    settle().await;
    assert_eq!(last_limit(&w), one("Game.exe", 0));
    assert_eq!(w.lock().synced.len(), 0);
    assert_eq!(w.lock().on.len(), 0);
    // Sync turned off from Settings with nothing running writes nothing.
    {
        let mut world = w.lock();
        world.limits.clear();
        world.settings.performance.sync_fps_to_refresh = false;
    }
    notify(&w);
    settle().await;
    assert_eq!(limits(&w), lim(&[]));

    // A restart after a crash: game-extras.json still knows what was on (here a launcher's sync limit, with the
    // game's own choice on another exe), and the start takes it off; the games' own choices stay remembered.
    extras.dispose().await;
    store_set(&w, "g2", 45, "Game2.exe");
    store_set(&w, "g3", 30, "Game3.exe");
    {
        let mut world = w.lock();
        world
            .synced
            .insert("g2".to_string(), "Launcher.exe".to_string());
        world.on.insert("g3".to_string(), "Game3.exe".to_string());
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game3.exe", 0), ("Launcher.exe", 0)]));
    assert_eq!(w.lock().synced.len(), 0);
    assert_eq!(w.lock().on.len(), 0);
    assert_eq!(w.lock().store.get("g3"), Some(&extras_of(30, "Game3.exe")));
    extras.dispose().await;
}

#[tokio::test]
async fn keeps_a_record_when_it_could_not_be_taken_off_and_retries_in_the_next_game() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.on.insert("g1".to_string(), "Game.exe".to_string());
        world.limit_fails = true;
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(limits(&w), lim(&[]));
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    w.lock().limit_fails = false;
    start_game_as(&w, &events, "g2", 20, "Other.exe");
    settle().await;
    assert!(limits(&w).contains(&("Game.exe".to_string(), 0)));
    assert!(!w.lock().on.contains_key("g1"));
    extras.dispose().await;
}

#[tokio::test]
async fn retries_limits_it_could_not_take_off_outside_games_until_they_are_gone_then_stops() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.on.insert("g1".to_string(), "Game.exe".to_string());
        world.limit_fails = true;
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    assert_eq!(timers_of(&w, LEFTOVER_RETRY_MS), 1);
    // Still not answering: backs off (the next try is two ticks away).
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    w.lock().limit_fails = false;
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    assert_eq!(limits(&w), lim(&[]));
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 0)]));
    assert_eq!(w.lock().on.len(), 0);
    assert_eq!(timers_of(&w, LEFTOVER_RETRY_MS), 0);
    extras.dispose().await;
}

#[tokio::test]
async fn stops_retrying_leftovers_when_rivatuner_is_not_installed_a_performance_change_tries_again()
{
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.on.insert("g1".to_string(), "Game.exe".to_string());
        world.limit_fails = true;
        world.rtss = rtss(RtssStatusState::Missing, None);
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert!(timers_of(&w, LEFTOVER_RETRY_MS) > 0);
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    // Nothing can work: the timer stops, the record stays.
    assert_eq!(timers_of(&w, LEFTOVER_RETRY_MS), 0);
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    {
        let mut world = w.lock();
        world.rtss = rtss(RtssStatusState::Running, None);
        world.limit_fails = false;
    }
    events.emit(PlayOutEvent::PerformanceStatus(perf_with(|p| {
        p.active = None;
        p.helper = Some(PowerHelperState::None);
    })));
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 0)]));
    assert_eq!(w.lock().on.len(), 0);
    extras.dispose().await;
}

#[tokio::test]
async fn stops_retrying_leftovers_when_no_power_helper_is_installed() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.on.insert("g1".to_string(), "Game.exe".to_string());
        world.limit_fails = true;
        world.perf = perf_with(|p| {
            p.active = None;
            p.helper = Some(PowerHelperState::Missing);
            p.watts = watts(WattsBackendStatusState::NotInstalled);
        });
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    assert_eq!(timers_of(&w, LEFTOVER_RETRY_MS), 0);
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    extras.dispose().await;
}

#[tokio::test]
async fn takes_leftovers_off_outside_games_as_soon_as_the_helper_answers_again() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.on.insert("g1".to_string(), "Game.exe".to_string());
        world.limit_fails = true;
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    w.lock().limit_fails = false;
    events.emit(PlayOutEvent::PerformanceStatus(perf_with(|p| {
        p.active = None;
        p.watts = watts(WattsBackendStatusState::Error);
    })));
    settle().await;
    events.emit(PlayOutEvent::PerformanceStatus(perf_with(|p| {
        p.active = None
    })));
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 0)]));
    assert_eq!(w.lock().on.len(), 0);
    assert_eq!(timers_of(&w, LEFTOVER_RETRY_MS), 0);
    extras.dispose().await;
}

#[tokio::test]
async fn retries_limits_a_session_end_could_not_take_off_and_no_timer_runs_with_nothing_left() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(w.lock().timers.len(), 0);
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    extras.set_frame_limit(40).await.unwrap();
    w.lock().limit_fails = true;
    end_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    w.lock().limit_fails = false;
    fire(&w, LEFTOVER_RETRY_MS, 1).await;
    assert_eq!(last_limit(&w), one("Game.exe", 0));
    assert_eq!(w.lock().timers.len(), 0);
    extras.dispose().await;
}

#[tokio::test]
async fn an_explicit_pick_also_takes_sync_limits_off_other_games() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.settings.performance.sync_fps_to_refresh = true;
        world
            .synced
            .insert("g9".to_string(), "Other.exe".to_string());
    }
    let extras = create(&w, &events);
    {
        let mut world = w.lock();
        world.running = running("g1", 10);
        world.procs = procs(&[(10, "Game.exe")]);
        world.hooked = Some("Game.exe".to_string());
    }
    extras.set_frame_limit(50).await.unwrap();
    assert_eq!(limits(&w), lim(&[("Other.exe", 0), ("Game.exe", 50)]));
    assert_eq!(w.lock().synced.len(), 0);
    extras.dispose().await;
}

// --- overlay extras: before the power helper is removed --------------------------------------------------------------

#[tokio::test]
async fn puts_every_profile_back_and_forgets_the_limits_keeps_them_when_that_failed() {
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Game.exe");
    w.lock()
        .synced
        .insert("g2".to_string(), "B.exe".to_string());
    let extras = create(&w, &events);
    w.lock().limit_fails = true;
    extras.before_helper_removed().await;
    assert_eq!(w.lock().store.len(), 1);
    w.lock().limit_fails = false;
    extras.before_helper_removed().await;
    assert_eq!(w.lock().restores, 1);
    assert_eq!(w.lock().store.len(), 0);
    assert_eq!(w.lock().synced.len(), 0);
    w.lock().helper = false;
    extras.before_helper_removed().await;
    assert_eq!(w.lock().restores, 1);
    extras.dispose().await;
}

// --- overlay extras: before the in-game check ------------------------------------------------------------------------

#[tokio::test]
async fn hides_the_rivatuner_tiles_and_never_limits_or_draws() {
    // Checked in a game (RTSS_TILES_VERIFIED): offered without the check's switch too.
    assert!(rtss_tiles_offered(Some(&HashMap::new())));
    assert!(rtss_tiles_offered(Some(&HashMap::from([(
        "PLAYOUT_RTSS_TILES".to_string(),
        "1".to_string()
    )]))));
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Game.exe");
    {
        let mut world = w.lock();
        world.settings.performance.perf_overlay = PerfOverlayLevel::Detailed;
        world.settings.performance.sync_fps_to_refresh = true;
    }
    let extras = create_with(&w, &events, Some("PlayOut.exe"), false, false);
    extras.start();
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    fire(&w, HOOK_RETRY_MS, 2).await;
    fire(&w, OSD_TICK_MS, 2).await;
    assert_eq!(limits(&w), lim(&[]));
    assert!(w.lock().osd.is_empty());
    let st = extras.status().await;
    assert!(!st.rtss_tiles);
    assert!(!st.frame_limit.available);
    assert_eq!(st.frame_limit.reason, Some(not_verified()));
    assert_eq!(st.frame_limit.fps, 60);
    assert!(!st.sync.enabled);
    assert!(!st.sync.available);
    assert_eq!(st.sync.reason, Some(not_verified()));
    assert!(!st.perf_overlay.available);
    assert_eq!(st.perf_overlay.reason, Some(not_verified()));
    assert_eq!(error_text(extras.set_frame_limit(30).await), not_verified());
    assert_eq!(error_text(extras.set_sync(true).await), not_verified());
    assert_eq!(
        error_text(extras.set_perf_overlay(PerfOverlayLevel::Fps).await),
        not_verified()
    );
    // Turning them off still works (and Auto HDR, CPU boost and the chips are unaffected).
    extras
        .set_perf_overlay(PerfOverlayLevel::Off)
        .await
        .unwrap();
    assert!(st.auto_hdr.available);
    extras.dispose().await;
}

// --- overlay extras: performance overlay checked, frame limit not yet ------------------------------------------------

#[tokio::test]
async fn offers_and_draws_the_performance_overlay_while_the_limit_and_sync_stay_hidden() {
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Game.exe");
    {
        let mut world = w.lock();
        world.settings.performance.perf_overlay = PerfOverlayLevel::Fps;
        world.settings.performance.sync_fps_to_refresh = true;
    }
    let extras = create_with(&w, &events, Some("PlayOut.exe"), false, true);
    extras.start();
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    fire(&w, HOOK_RETRY_MS, 2).await;
    fire(&w, OSD_TICK_MS, 2).await;
    assert_eq!(limits(&w), lim(&[]));
    assert!(!w.lock().osd.is_empty());
    let st = extras.status().await;
    assert!(!st.rtss_tiles);
    assert!(st.osd_tile);
    assert!(!st.frame_limit.available);
    assert_eq!(st.frame_limit.reason, Some(not_verified()));
    assert!(!st.sync.enabled);
    assert!(!st.sync.available);
    assert_eq!(st.sync.reason, Some(not_verified()));
    assert!(st.perf_overlay.available);
    assert_eq!(error_text(extras.set_frame_limit(30).await), not_verified());
    extras
        .set_perf_overlay(PerfOverlayLevel::Detailed)
        .await
        .unwrap();
    extras.dispose().await;
}

// --- overlay extras: game start --------------------------------------------------------------------------------------

#[tokio::test]
async fn keeps_watching_after_it_settled_a_game_hooked_after_its_launcher_gets_the_limit() {
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Launcher.exe");
    let extras = create(&w, &events);
    extras.start();
    w.lock().hooked = Some("Launcher.exe".to_string());
    start_game_as(&w, &events, "g1", 10, "Launcher.exe");
    settle().await;
    assert_eq!(limits(&w), lim(&[("Launcher.exe", 60)]));
    // Settled on the launcher: the fast retries stop, the slow watch goes on.
    fire(&w, HOOK_RETRY_MS, 2).await;
    assert_eq!(limits(&w).len(), 1);
    w.lock().hooked = Some("Game-Win64.exe".to_string());
    fire(&w, HOOK_WATCH_MS, 1).await;
    assert_eq!(
        limits(&w)[1..],
        lim(&[("Launcher.exe", 0), ("Game-Win64.exe", 60)])
    );
    assert_eq!(
        w.lock().store.get("g1"),
        Some(&extras_of(60, "Game-Win64.exe"))
    );
    // The hook gone (the game's entry left): never back to a fallback.
    w.lock().hooked = None;
    fire(&w, HOOK_WATCH_MS, 2).await;
    assert_eq!(limits(&w).len(), 3);
    // The session ends: the limit comes off and the watch stops.
    end_game(&w, &events);
    settle().await;
    assert_eq!(last_limit(&w), one("Game-Win64.exe", 0));
    assert_eq!(
        w.lock().store.get("g1"),
        Some(&extras_of(60, "Game-Win64.exe"))
    );
    let n = limits(&w).len();
    w.lock().hooked = Some("Other.exe".to_string());
    fire(&w, HOOK_WATCH_MS, 1).await;
    assert_eq!(limits(&w).len(), n);
    extras.dispose().await;
}

#[tokio::test]
async fn after_the_60_s_fallback_a_game_hooked_later_still_gets_the_limit() {
    let (w, events) = setup();
    w.lock().settings.performance.sync_fps_to_refresh = true;
    let extras = create(&w, &events);
    extras.start();
    start_game_as(&w, &events, "g2", 20, "Game2Launcher.exe");
    settle().await;
    fire(&w, HOOK_RETRY_MS, HOOK_WAIT_MS / HOOK_RETRY_MS).await;
    assert_eq!(limits(&w), lim(&[("Game2Launcher.exe", 120)]));
    w.lock().hooked = Some("Game2.exe".to_string());
    fire(&w, HOOK_WATCH_MS, 1).await;
    assert_eq!(
        limits(&w)[1..],
        lim(&[("Game2Launcher.exe", 0), ("Game2.exe", 120)])
    );
    assert_eq!(
        w.lock().synced.get("g2").map(String::as_str),
        Some("Game2.exe")
    );
    extras.dispose().await;
}

#[tokio::test]
async fn puts_the_stored_choice_on_again_at_once_and_moves_it_to_the_exe_rtss_hooks() {
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Game.exe");
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    start_game_as(&w, &events, "g1", 10, "Launcher.exe");
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 60)]));
    w.lock().hooked = Some("Game-Shipping.exe".to_string());
    fire(&w, HOOK_RETRY_MS, 1).await;
    assert_eq!(
        limits(&w)[1..],
        lim(&[("Game.exe", 0), ("Game-Shipping.exe", 60)])
    );
    assert_eq!(
        w.lock().store.get("g1"),
        Some(&extras_of(60, "Game-Shipping.exe"))
    );
    // Done: the wait stops.
    let n = limits(&w).len();
    fire(&w, HOOK_RETRY_MS, 3).await;
    assert_eq!(limits(&w).len(), n);
    extras.dispose().await;
}

#[tokio::test]
async fn with_sync_on_waits_for_the_hook_then_falls_back_to_the_process_name() {
    let (w, events) = setup();
    w.lock().settings.performance.sync_fps_to_refresh = true;
    let extras = create(&w, &events);
    extras.start();
    start_game_as(&w, &events, "g2", 20, "Game2.exe");
    settle().await;
    assert_eq!(limits(&w), lim(&[]));
    fire(&w, HOOK_RETRY_MS, HOOK_WAIT_MS / HOOK_RETRY_MS).await;
    assert_eq!(limits(&w), lim(&[("Game2.exe", 120)]));
    extras.dispose().await;
}

#[tokio::test]
async fn puts_back_an_earlier_limit_for_a_game_without_a_choice_once_hooked() {
    // (repairs drift)
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 0)]));
    extras.dispose().await;
}

#[tokio::test]
async fn excludes_playout_itself_once_in_a_game_only_and_writes_nothing_at_the_end_of_a_game_without_a_limit(
) {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    events.emit(PlayOutEvent::PerformanceStatus(perf_with(|p| {
        p.active = Some(PowerChoice::Silent)
    })));
    settle().await;
    // Outside games the power helper is not asked for anything.
    assert!(w.lock().self_excluded.is_empty());
    start_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().self_excluded, vec!["PlayOut.exe".to_string()]);
    events.emit(PlayOutEvent::PerformanceStatus(perf_with(|p| {
        p.active = Some(PowerChoice::Balanced)
    })));
    settle().await;
    assert_eq!(w.lock().self_excluded, vec!["PlayOut.exe".to_string()]);
    let n = limits(&w).len();
    end_game(&w, &events);
    settle().await;
    assert_eq!(limits(&w).len(), n);
    extras.dispose().await;
}

#[tokio::test]
async fn takes_a_games_limit_off_at_its_end_and_puts_it_on_again_at_its_next_start() {
    let (w, events) = setup();
    store_set(&w, "g1", 60, "Game.exe");
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(limits(&w), lim(&[]));
    w.lock().hooked = Some("Game.exe".to_string());
    start_game(&w, &events);
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 60)]));
    assert_eq!(w.lock().on.get("g1").map(String::as_str), Some("Game.exe"));
    end_game(&w, &events);
    settle().await;
    assert_eq!(limits(&w), lim(&[("Game.exe", 60), ("Game.exe", 0)]));
    assert_eq!(w.lock().on.len(), 0);
    assert_eq!(w.lock().store.get("g1"), Some(&extras_of(60, "Game.exe")));
    start_game(&w, &events);
    settle().await;
    assert_eq!(last_limit(&w), one("Game.exe", 60));
    extras.dispose().await;
}

#[tokio::test]
async fn does_not_exclude_itself_in_development_or_without_the_helper() {
    let (w, events) = setup();
    let extras = create_with(&w, &events, None, true, true);
    extras.start();
    start_game(&w, &events);
    settle().await;
    assert!(w.lock().self_excluded.is_empty());
    extras.dispose().await;
    w.lock().helper = false;
    let extras = create(&w, &events);
    extras.start();
    start_game(&w, &events);
    settle().await;
    assert!(w.lock().self_excluded.is_empty());
    extras.dispose().await;
}

// --- overlay extras: performance overlay -----------------------------------------------------------------------------

#[tokio::test]
async fn draws_once_a_second_while_a_game_runs_and_releases_the_slot_at_off_game_end_and_dispose() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    // At start: a slot a crashed PlayOut left behind is released.
    assert_eq!(w.lock().osd_releases, 1);
    let s = extras
        .set_perf_overlay(PerfOverlayLevel::Detailed)
        .await
        .unwrap();
    assert_eq!(
        w.lock().settings.performance.perf_overlay,
        PerfOverlayLevel::Detailed
    );
    assert!(w.lock().osd.is_empty()); // no game
    assert_eq!(s.perf_overlay.level, PerfOverlayLevel::Detailed);
    assert!(!s.perf_overlay.drawing);
    w.lock().game_fps = Some((119.6, Some(8.4)));
    start_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().osd.len(), 1);
    let first = w.lock().osd[0].clone();
    assert!(first.contains("120 FPS"), "{first}");
    assert!(first.contains("CPU 35%"), "{first}");
    assert!(first.contains("15 W"), "{first}");
    fire(&w, OSD_TICK_MS, 2).await;
    assert_eq!(w.lock().osd.len(), 3);
    assert!(extras.status().await.perf_overlay.drawing);
    extras
        .set_perf_overlay(PerfOverlayLevel::Full)
        .await
        .unwrap();
    fire(&w, OSD_TICK_MS, 1).await;
    let last = w.lock().osd.last().cloned().expect("a text");
    assert!(last.contains("RAM 62%"), "{last}");
    assert!(last.contains("80%"), "{last}");
    let s = extras
        .set_perf_overlay(PerfOverlayLevel::Off)
        .await
        .unwrap();
    assert_eq!(w.lock().osd_releases, 2);
    assert_eq!(s.perf_overlay.level, PerfOverlayLevel::Off);
    assert!(!s.perf_overlay.drawing);
    let n = w.lock().osd.len();
    fire(&w, OSD_TICK_MS, 2).await;
    assert_eq!(w.lock().osd.len(), n);
    extras
        .set_perf_overlay(PerfOverlayLevel::Fps)
        .await
        .unwrap();
    let last = w.lock().osd.last().cloned().expect("a text");
    assert!(last.starts_with("120 FPS"), "{last}");
    end_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().osd_releases, 3);
    extras.dispose().await;
    assert_eq!(w.lock().osd_releases, 4);
}

#[tokio::test]
async fn tries_a_release_that_did_not_go_through_again_and_stops_once_it_went_through() {
    let (w, events) = setup();
    w.lock().osd_release_ok = false;
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(w.lock().osd_releases, 1);
    fire(&w, OSD_RELEASE_RETRY_MS, 2).await;
    assert_eq!(w.lock().osd_releases, 3);
    w.lock().osd_release_ok = true;
    fire(&w, OSD_RELEASE_RETRY_MS, 1).await;
    assert_eq!(w.lock().osd_releases, 4);
    fire(&w, OSD_RELEASE_RETRY_MS, 3).await;
    assert_eq!(w.lock().osd_releases, 4);
    extras.dispose().await;
}

#[tokio::test]
async fn says_it_draws_only_for_playout_games_over_a_game_started_elsewhere() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    overlay_over(&w, "SteamGame.exe");
    let s = extras.status().await;
    assert!(!s.perf_overlay.available);
    assert_eq!(s.perf_overlay.reason, Some(playout_games_only()));
    // Over the desktop it can be set ahead of a game.
    overlay_over(&w, "explorer.exe");
    assert!(extras.status().await.perf_overlay.available);
    extras.dispose().await;
}

#[tokio::test]
async fn falls_back_to_dynamic_tdps_frame_rate() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.settings.performance.perf_overlay = PerfOverlayLevel::Fps;
        world.perf = perf_with(|p| {
            p.active = Some(PowerChoice::Dynamic);
            p.dynamic = Some(DynamicTdpStatus {
                target_fps: 60,
                state: DynamicTdpStatusState::Holding,
                fps: Some(58.7),
                frame_time_ms: None,
                watts: Some(12.0),
            });
        });
        world.running = running("g1", 1);
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    let first = w.lock().osd.first().cloned().expect("a text");
    assert!(first.starts_with("59 FPS"), "{first}");
    extras.dispose().await;
}

// --- overlay extras: live stats --------------------------------------------------------------------------------------

#[tokio::test]
async fn reads_rtss_first_then_presentmon_and_asks_for_watts_at_most_every_5_s() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    w.lock().game_fps = Some((87.4, Some(11.4)));
    assert_eq!(
        extras.live_stats().await,
        LiveStats {
            fps: Some(87.0),
            frame_time_ms: Some(11.4),
            fps_source: Some(LiveStatsFpsSource::Rtss),
            watts: Some(15.0)
        }
    );
    settle().await;
    assert_eq!(w.lock().refreshes, 1);
    extras.live_stats().await;
    settle().await;
    assert_eq!(w.lock().refreshes, 1);
    {
        let mut world = w.lock();
        world.now += 5_000;
        world.game_fps = None;
        world.perf = perf_with(|p| {
            p.active = Some(PowerChoice::Dynamic);
            p.dynamic = Some(DynamicTdpStatus {
                target_fps: 60,
                state: DynamicTdpStatusState::Holding,
                fps: Some(59.6),
                frame_time_ms: Some(16.8),
                watts: Some(11.0),
            });
        });
    }
    assert_eq!(
        extras.live_stats().await,
        LiveStats {
            fps: Some(60.0),
            frame_time_ms: Some(16.8),
            fps_source: Some(LiveStatsFpsSource::Presentmon),
            watts: Some(11.0)
        }
    );
    settle().await;
    assert_eq!(w.lock().refreshes, 2);
    w.lock().perf = perf_with(|p| p.watts = watts(WattsBackendStatusState::NotInstalled));
    assert_eq!(
        extras.live_stats().await,
        LiveStats {
            fps: None,
            frame_time_ms: None,
            fps_source: None,
            watts: None
        }
    );
    extras.dispose().await;
}

// --- overlay extras: CPU boost ---------------------------------------------------------------------------------------

#[tokio::test]
async fn edits_customs_own_boost() {
    let (w, events) = setup();
    w.lock().perf = perf_with(|p| p.active = Some(PowerChoice::Custom));
    let extras = create(&w, &events);
    let s = extras.set_cpu_boost(false).await.unwrap();
    assert_eq!(
        w.lock()
            .settings
            .performance
            .profiles
            .get(&PowerProfileId::Custom)
            .map(|c| c.cpu_boost),
        Some(false)
    );
    assert_eq!(
        s.cpu_boost,
        CpuBoostStatus {
            enabled: false,
            available: true,
            reason: None,
            profile: Some(PowerChoice::Custom),
            overridden: false
        }
    );
    extras.dispose().await;
}

#[tokio::test]
async fn overrides_a_preset_and_removes_the_override_when_set_back_to_its_own_value() {
    let (w, events) = setup();
    w.lock().perf = perf_with(|p| p.active = Some(PowerChoice::Balanced));
    let extras = create(&w, &events);
    let s = extras.set_cpu_boost(false).await.unwrap();
    assert_eq!(
        w.lock().settings.performance.boost_overrides,
        IndexMap::from([(BoostPresetId::Balanced, false)])
    );
    assert_eq!(
        w.lock()
            .settings
            .performance
            .profiles
            .get(&PowerProfileId::Balanced)
            .map(|c| c.cpu_boost),
        Some(true)
    );
    assert_eq!(
        s.cpu_boost,
        CpuBoostStatus {
            enabled: false,
            available: true,
            reason: None,
            profile: Some(PowerChoice::Balanced),
            overridden: true
        }
    );
    let s = extras.set_cpu_boost(true).await.unwrap();
    assert!(w.lock().settings.performance.boost_overrides.is_empty());
    assert!(s.cpu_boost.enabled);
    assert!(!s.cpu_boost.overridden);
    extras.dispose().await;
}

#[tokio::test]
async fn is_managed_by_dynamic_tdp_and_needs_a_profile() {
    let (w, events) = setup();
    w.lock().perf = perf_with(|p| p.active = Some(PowerChoice::Dynamic));
    let extras = create(&w, &events);
    let s = extras.status().await;
    assert!(!s.cpu_boost.available);
    assert_eq!(
        s.cpu_boost.reason.as_deref(),
        Some("Managed by Dynamic TDP")
    );
    assert!(error_text(extras.set_cpu_boost(false).await).contains("Managed by Dynamic TDP"));
    w.lock().perf = perf_with(|p| p.active = None);
    let s = extras.status().await;
    assert!(!s.cpu_boost.available);
    assert_eq!(
        s.cpu_boost.reason.as_deref(),
        Some("Choose a power profile first")
    );
    assert!(w.lock().settings.performance.boost_overrides.is_empty());
    extras.dispose().await;
}

// --- overlay extras: Auto HDR ----------------------------------------------------------------------------------------

fn record(want: Option<bool>, before: Option<Option<bool>>) -> AutoHdrRecord {
    AutoHdrRecord { want, before }
}

#[tokio::test]
async fn writes_the_switch_while_windows_hdr_is_on_for_the_session_only() {
    let (w, events) = setup();
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    let s = extras.status().await;
    assert_eq!(
        s.auto_hdr,
        AutoHdrStatus {
            enabled: Some(true),
            hdr_on: Some(true),
            available: true,
            reason: None,
            note: auto_hdr_note()
        }
    );
    // Outside games it is not changed.
    assert!(error_text(extras.set_auto_hdr(false).await).contains("Start a game first"));
    assert!(w.lock().auto_hdr_writes.is_empty());
    start_game(&w, &events);
    settle().await;
    let s = extras.set_auto_hdr(false).await.unwrap();
    assert_eq!(w.lock().auto_hdr_writes, vec![false]);
    assert_eq!(s.auto_hdr.enabled, Some(false));
    assert_eq!(
        w.lock().auto_hdr_record,
        record(Some(false), Some(Some(true)))
    );
    // The game ends: Windows' own value comes back; the choice is kept for the next game.
    end_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().auto_hdr_writes, vec![false, true]);
    assert_eq!(w.lock().auto_hdr_record, record(Some(false), None));
    start_game(&w, &events);
    settle().await;
    assert_eq!(w.lock().auto_hdr_writes, vec![false, true, false]);
    assert_eq!(
        w.lock().auto_hdr_record,
        record(Some(false), Some(Some(true)))
    );
    extras.dispose().await;
}

#[tokio::test]
async fn puts_back_at_start_what_a_crash_left_on() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.auto_hdr = Some(false);
        world.auto_hdr_record = record(Some(false), Some(Some(true)));
    }
    let extras = create(&w, &events);
    extras.start();
    settle().await;
    assert_eq!(w.lock().auto_hdr_writes, vec![true]);
    assert_eq!(w.lock().auto_hdr_record, record(Some(false), None));
    extras.dispose().await;
}

#[tokio::test]
async fn is_unavailable_while_windows_hdr_is_off() {
    let (w, events) = setup();
    {
        let mut world = w.lock();
        world.hdr = Some((true, false));
        world.running = running("g1", 10);
    }
    let extras = create(&w, &events);
    let s = extras.status().await;
    assert!(!s.auto_hdr.available);
    assert_eq!(s.auto_hdr.hdr_on, Some(false));
    assert_eq!(
        s.auto_hdr.reason.as_deref(),
        Some("Turn on HDR in Windows display settings first")
    );
    assert!(error_text(extras.set_auto_hdr(true).await).contains("Turn on HDR"));
    assert!(w.lock().auto_hdr_writes.is_empty());
    extras.dispose().await;
}

#[tokio::test]
async fn stays_available_when_the_hdr_state_cannot_be_read() {
    let (w, events) = setup();
    w.lock().hdr = None;
    let extras = create(&w, &events);
    let s = extras.status().await;
    assert!(s.auto_hdr.available);
    assert_eq!(s.auto_hdr.hdr_on, None);
    extras.dispose().await;
}
