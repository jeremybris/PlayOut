use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::defaults::default_settings;
use playout_shared::memory::{
    MemoryPassReason, MemoryPassResult, MemoryPassSteps, MemoryStatus, MemoryStep, MemoryStepState,
    MemorySystemTier, MemoryTier,
};
use playout_shared::overlay::{DisplayMode, MediaAction, MediaSession};
use playout_shared::types::{
    Game, GameUserPatch, LaunchResult, PlayOutEvent, PlayOutEventName, SessionEndedPayload,
    SessionStartedPayload, Settings,
};
use serde_json::json;
use tokio::sync::Semaphore;

use super::planner::{COOLDOWN_MS, PASS_TIMEOUT_MS, SAMPLE_MS, SESSION_DELAY_MS, SKIP_BACKOFF_MS};
use super::service::{
    create_memory_service, foreground_unknown_message, game_unknown_message, helper_busy_message,
    not_running_message, pass_log_line, steps_text, still_finishing_message, DefaultMemoryIo,
    MemoryEvents, MemoryIntervalFn, MemoryIo, MemoryLogLevel, MemoryService, MemoryServiceDeps,
    MemorySettings, MemoryTimeoutFn, MemoryTimer, HELPER_FALLBACK_WITHIN_MS, SETTLE_MS,
};
use super::trim_cs::TrimCounts;
use crate::launcher::process_monitor::ProcessInfo;
use crate::launcher::types::{
    ChildProcess, GameProcess, LaunchOptions, LauncherService, RunningGame, TrackOptions,
};
use crate::logger::Logger;
use crate::native_host::native_ops::{
    DisplayModes, ForegroundWindow, HdrState, NativeOps, OsdResult, PauseResult, Rect,
    SetDisplayModeResult,
};
use crate::overlay::suite::OverlaySuiteLibrary;
use crate::performance::helper::protocol::{
    HelperMemoryBusyError, HelperMemoryResult, MemoryTrimOptions,
};
use crate::performance::service::MemoryHelper;
use crate::rtss::memory::RtssSnapshot;
use crate::system::perf::MemorySample;

const OWN: u32 = 9000;
const GAME: u32 = 5000;
const DISCORD: u32 = 6000;
const CHROME: u32 = 6004;
const GB: f64 = 1024.0;

fn proc(pid: u32, name: &str, path: Option<&str>, parent_pid: u32) -> ProcessInfo {
    ProcessInfo {
        pid,
        parent_pid: Some(parent_pid),
        name: name.to_string(),
        path: path.map(str::to_string),
        session_id: 1,
        ..Default::default()
    }
}

fn list() -> Vec<ProcessInfo> {
    vec![
        proc(4, "System", None, 0),
        proc(
            OWN,
            "PlayOut.exe",
            Some("C:\\Program Files\\PlayOut\\PlayOut.exe"),
            700,
        ),
        proc(
            OWN + 4,
            "PlayOut.exe",
            Some("C:\\Program Files\\PlayOut\\PlayOut.exe"),
            OWN,
        ),
        proc(GAME, "halo.exe", Some("D:\\Games\\Halo\\halo.exe"), 700),
        proc(
            DISCORD,
            "Discord.exe",
            Some("C:\\Users\\p\\AppData\\Local\\Discord\\Discord.exe"),
            700,
        ),
        proc(
            CHROME,
            "chrome.exe",
            Some("C:\\Program Files\\Google\\Chrome\\chrome.exe"),
            700,
        ),
        proc(700, "explorer.exe", Some("C:\\Windows\\explorer.exe"), 600),
        proc(800, "MsMpEng.exe", None, 600),
    ]
}

/// Holds something open until released (TS: a promise and its `release`). Never released = never resolves.
type Gate = Arc<Semaphore>;

fn gate() -> Gate {
    Arc::new(Semaphore::new(0))
}

fn release(gate: &Gate) {
    gate.add_permits(1);
}

async fn wait(gate: Option<Gate>) {
    if let Some(gate) = gate {
        // The permit goes back when it is dropped, so everyone waiting gets through.
        let _ = gate.acquire().await;
    }
}

struct Interval {
    id: u64,
    f: MemoryIntervalFn,
    ms: i64,
    cleared: bool,
}

struct Timeout {
    id: u64,
    f: Option<MemoryTimeoutFn>,
    at: i64,
    cleared: bool,
}

type EventListenerFn = Arc<dyn Fn(&PlayOutEvent) + Send + Sync>;
type SettingsListenerFn = Arc<dyn Fn(&Settings) + Send + Sync>;

struct World {
    now: i64,
    available_mb: f64,
    total_mb: f64,
    /// Available memory after a trim (what the pass "frees").
    after_trim_mb: f64,
    list: Vec<ProcessInfo>,
    /// The running game's id.
    running: Option<String>,
    game_procs: Vec<u32>,
    /// The process of the window in front; None: the native worker could not read it.
    foreground_pid: Option<i64>,
    /// How often the process list and the window in front were read.
    list_reads: usize,
    foreground_reads: usize,
    /// The createdBefore each trim (either tier) was given.
    cutoffs: Vec<i64>,
    helper: Option<Arc<dyn MemoryHelper>>,
    /// Set to hold the question "is the helper ready?" open until released.
    helper_gate: Option<Gate>,
    tier: MemorySystemTier,
    trims: Vec<(Vec<i64>, bool)>,
    /// (pids, shell, purgeBelowMb).
    helper_calls: Vec<(Vec<i64>, bool, f64)>,
    /// Set to hold a trim open until released.
    gate: Option<Gate>,
    /// How long PlayOut's own trim says it took; None: it does not say.
    trim_ms: Option<i64>,
    intervals: Vec<Interval>,
    timeouts: Vec<Timeout>,
    events: Vec<PlayOutEvent>,
    listeners: Vec<(u64, PlayOutEventName, EventListenerFn)>,
    settings_listeners: Vec<(u64, SettingsListenerFn)>,
    settings: Settings,
    /// What the service logged (TS: the mocked logger's calls).
    logs: Vec<(MemoryLogLevel, String)>,
    next_id: u64,
}

type W = Arc<Mutex<World>>;

impl World {
    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// TS beforeEach: the setting on, 8 of 16 GB available, PlayOut's own window in front.
fn world() -> W {
    let mut settings = default_settings();
    settings.performance.memory.enabled = true;
    Arc::new(Mutex::new(World {
        now: 1_700_000_000_000,
        available_mb: 8.0 * GB,
        total_mb: 16.0 * GB,
        after_trim_mb: 9.0 * GB,
        list: list(),
        running: None,
        game_procs: Vec::new(),
        // PlayOut's own window is in front unless a test says otherwise.
        foreground_pid: Some(i64::from(OWN)),
        list_reads: 0,
        foreground_reads: 0,
        cutoffs: Vec::new(),
        helper: None,
        helper_gate: None,
        tier: MemorySystemTier::Missing,
        trims: Vec::new(),
        helper_calls: Vec::new(),
        gate: None,
        trim_ms: None,
        intervals: Vec::new(),
        timeouts: Vec::new(),
        events: Vec::new(),
        listeners: Vec::new(),
        settings_listeners: Vec::new(),
        settings,
        logs: Vec::new(),
        next_id: 0,
    }))
}

fn step(state: MemoryStepState, detail: Option<&str>, ms: Option<i64>) -> MemoryStep {
    MemoryStep {
        state,
        detail: detail.map(str::to_string),
        ms,
    }
}

fn done() -> MemoryStep {
    step(MemoryStepState::Done, None, None)
}

fn only_working_sets(working_sets: MemoryStep) -> MemoryPassSteps {
    MemoryPassSteps {
        working_sets,
        modified_list: None,
        low_priority_standby: None,
        standby: None,
        combine: None,
    }
}

fn system_result() -> HelperMemoryResult {
    HelperMemoryResult {
        counts: TrimCounts {
            trimmed: 40,
            denied: 3,
            skipped: 1,
            gone: 1,
            ms: None,
        },
        steps: MemoryPassSteps {
            working_sets: done(),
            modified_list: Some(done()),
            low_priority_standby: Some(done()),
            standby: Some(step(
                MemoryStepState::Skipped,
                Some("enough memory is free"),
                None,
            )),
            combine: Some(step(
                MemoryStepState::Failed,
                Some("this Windows version does not support it"),
                None,
            )),
        },
        total_ms: None,
    }
}

/// What the fake helper answers a cleanup with.
#[derive(Clone)]
enum HelperAnswer {
    Result(HelperMemoryResult),
    /// An ordinary Error.
    Fails(String),
    /// A HelperMemoryBusyError.
    Busy(String),
}

struct FakeHelper {
    w: W,
    answer: HelperAnswer,
}

#[async_trait]
impl MemoryHelper for FakeHelper {
    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        _timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        let gate = {
            let mut w = self.w.lock();
            w.helper_calls
                .push((pids.to_vec(), options.shell, options.purge_below_mb));
            w.cutoffs.push(options.created_before);
            w.gate.clone()
        };
        wait(gate).await;
        match &self.answer {
            HelperAnswer::Fails(message) => Err(anyhow!(message.clone())),
            HelperAnswer::Busy(message) => {
                Err(HelperMemoryBusyError::new(message.clone(), None).into())
            }
            HelperAnswer::Result(result) => {
                let mut w = self.w.lock();
                w.available_mb = w.after_trim_mb;
                Ok(result.clone())
            }
        }
    }
}

fn helper_with(w: &W, answer: HelperAnswer) -> Option<Arc<dyn MemoryHelper>> {
    Some(Arc::new(FakeHelper {
        w: w.clone(),
        answer,
    }))
}

fn helper(w: &W) -> Option<Arc<dyn MemoryHelper>> {
    helper_with(w, HelperAnswer::Result(system_result()))
}

/// Calls the listeners of `name` (TS emitEvent). The listeners never look at the payload.
fn emit_event(w: &W, name: PlayOutEventName, event: &PlayOutEvent) {
    let listeners: Vec<EventListenerFn> = w
        .lock()
        .listeners
        .iter()
        .filter(|(_, of, _)| *of == name)
        .map(|(_, _, l)| l.clone())
        .collect();
    for l in listeners {
        l(event);
    }
}

fn session_started(w: &W) {
    emit_event(
        w,
        PlayOutEventName::SessionStarted,
        &PlayOutEvent::SessionStarted(SessionStartedPayload {
            game_id: "g1".to_string(),
            started_at: String::new(),
        }),
    );
}

fn session_ended(w: &W) {
    emit_event(
        w,
        PlayOutEventName::SessionEnded,
        &PlayOutEvent::SessionEnded(SessionEndedPayload {
            game_id: "g1".to_string(),
            started_at: String::new(),
            ended_at: String::new(),
            minutes: 0,
        }),
    );
}

/// 'performance:status' with a payload nobody reads (TS: `{} as PlayOutEvents['performance:status']`).
fn performance_status(w: &W) {
    emit_event(
        w,
        PlayOutEventName::PerformanceStatus,
        &PlayOutEvent::SessionStarted(SessionStartedPayload::default()),
    );
}

/// Lets the pass's tasks run (their awaits resolve at once in this world).
async fn settle() {
    for _ in 0..80 {
        tokio::task::yield_now().await;
    }
}

/// Runs the timers that are due at world.now (a session pass, the pass timeout).
fn fire_timeouts(w: &W) {
    let due: Vec<MemoryTimeoutFn> = {
        let mut w = w.lock();
        let now = w.now;
        w.timeouts
            .iter_mut()
            .filter(|t| !t.cleared && t.at <= now)
            .filter_map(|t| {
                t.cleared = true;
                t.f.take()
            })
            .collect()
    };
    for f in due {
        f();
    }
}

/// One memory sample, as the 30 s sampler takes it.
fn sample(w: &W) {
    let fns: Vec<MemoryIntervalFn> = w
        .lock()
        .intervals
        .iter()
        .filter(|i| !i.cleared)
        .map(|i| i.f.clone())
        .collect();
    for f in fns {
        f();
    }
}

struct FakeSettings(W);

impl MemorySettings for FakeSettings {
    fn get(&self) -> Settings {
        self.0.lock().settings.clone()
    }

    fn on_change(&self, listener: Box<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        let id = {
            let mut w = self.0.lock();
            let id = w.id();
            w.settings_listeners.push((id, Arc::from(listener)));
            id
        };
        let w = self.0.clone();
        Box::new(move || {
            w.lock()
                .settings_listeners
                .retain(|(other, _)| *other != id)
        })
    }
}

struct FakeEvents(W);

impl MemoryEvents for FakeEvents {
    fn emit(&self, event: PlayOutEvent) {
        self.0.lock().events.push(event);
    }

    fn on(
        &self,
        event: PlayOutEventName,
        listener: Box<dyn Fn(&PlayOutEvent) + Send + Sync>,
    ) -> Unsubscribe {
        let id = {
            let mut w = self.0.lock();
            let id = w.id();
            w.listeners.push((id, event, Arc::from(listener)));
            id
        };
        let w = self.0.clone();
        Box::new(move || w.lock().listeners.retain(|(other, _, _)| *other != id))
    }
}

struct FakeLauncher(W);

#[async_trait]
impl LauncherService for FakeLauncher {
    async fn launch(&self, _game: &Game, _options: Option<LaunchOptions>) -> LaunchResult {
        unreachable!("the memory service starts no game")
    }

    fn running(&self) -> Option<RunningGame> {
        self.0.lock().running.clone().map(|game_id| RunningGame {
            game_id,
            ..Default::default()
        })
    }

    fn track(&self, _game: &Game, _child: ChildProcess, _options: Option<TrackOptions>) {
        unreachable!("the memory service tracks no game")
    }

    async fn stop(&self, _game_id: &str) -> bool {
        unreachable!("the memory service stops no game")
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(self
            .0
            .lock()
            .game_procs
            .iter()
            .map(|&pid| GameProcess {
                pid,
                ..Default::default()
            })
            .collect())
    }

    async fn processes(&self) -> anyhow::Result<Vec<ProcessInfo>> {
        let mut w = self.0.lock();
        w.list_reads += 1;
        Ok(w.list.clone())
    }

    fn dispose(&self) {}
}

struct FakeLibrary;

impl OverlaySuiteLibrary for FakeLibrary {
    fn get_game(&self, id: &str) -> Option<Game> {
        if id != "g1" {
            return None;
        }
        // `{ id, installDir: 'D:\\Games\\Halo' } as Game`, with the fields a Game must have.
        Some(
            serde_json::from_value(json!({
                "id": id,
                "source": "battlenet",
                "externalId": "x",
                "platformId": "pc",
                "title": "",
                "sortTitle": "",
                "installed": true,
                "installDir": "D:\\Games\\Halo",
                "launch": { "kind": "uri", "uri": "battlenet://x" },
                "tracking": { "mode": "none" },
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
            .expect("a game"),
        )
    }

    fn update_game(&self, _id: &str, _patch: GameUserPatch) -> anyhow::Result<()> {
        unreachable!("the memory service changes no game")
    }
}

struct FakeNative(W);

#[async_trait]
impl NativeOps for FakeNative {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        let mut w = self.0.lock();
        w.foreground_reads += 1;
        w.foreground_pid.map(|pid| ForegroundWindow {
            hwnd: String::new(),
            pid,
            exe: String::new(),
            title: String::new(),
            rect: Rect::default(),
            monitor: None,
            fullscreen: false,
            exclusive: false,
        })
    }

    async fn focus(&self, _hwnd: &str) -> bool {
        unreachable!()
    }

    async fn restore(&self, _hwnd: &str) {
        unreachable!()
    }

    async fn display_modes(&self, _device: &str) -> anyhow::Result<DisplayModes> {
        unreachable!()
    }

    async fn set_display_mode(
        &self,
        _device: &str,
        _mode: &DisplayMode,
    ) -> anyhow::Result<SetDisplayModeResult> {
        unreachable!()
    }

    async fn media_session(&self) -> Option<MediaSession> {
        unreachable!()
    }

    async fn media_control(&self, _action: MediaAction) {
        unreachable!()
    }

    async fn pause_process(&self, _pid: i64, _pause: bool, _created: Option<i64>) -> PauseResult {
        unreachable!()
    }

    async fn rtss_snapshot(&self) -> Option<RtssSnapshot> {
        unreachable!()
    }

    async fn rtss_osd(&self, _owner: &str, _text: Option<&str>) -> OsdResult {
        unreachable!()
    }

    async fn rtss_request_profile_update(&self) -> i64 {
        unreachable!()
    }

    async fn hdr_state(&self, _device: &str) -> Option<HdrState> {
        unreachable!()
    }

    async fn trim_working_sets(
        &self,
        pids: &[i64],
        shell: bool,
        created_before: i64,
    ) -> anyhow::Result<TrimCounts> {
        let gate = {
            let mut w = self.0.lock();
            w.trims.push((pids.to_vec(), shell));
            w.cutoffs.push(created_before);
            w.gate.clone()
        };
        wait(gate).await;
        let mut w = self.0.lock();
        w.available_mb = w.after_trim_mb;
        Ok(TrimCounts {
            trimmed: pids.len() as i64,
            denied: 2,
            skipped: 1,
            gone: 0,
            ms: w.trim_ms,
        })
    }

    fn dispose(&self) {}
}

struct FakeIo(W);

#[async_trait]
impl MemoryIo for FakeIo {
    fn memory(&self) -> MemorySample {
        let w = self.0.lock();
        MemorySample {
            total_mb: w.total_mb,
            available_mb: w.available_mb,
            used_mb: w.total_mb - w.available_mb,
        }
    }

    fn now(&self) -> i64 {
        self.0.lock().now
    }

    async fn sleep(&self, ms: i64) {
        self.0.lock().now += ms;
    }

    fn set_interval(&self, f: MemoryIntervalFn, ms: i64) -> MemoryTimer {
        let mut w = self.0.lock();
        let id = w.id();
        w.intervals.push(Interval {
            id,
            f,
            ms,
            cleared: false,
        });
        MemoryTimer(id)
    }

    fn clear_interval(&self, handle: MemoryTimer) {
        for i in self.0.lock().intervals.iter_mut() {
            if i.id == handle.0 {
                i.cleared = true;
            }
        }
    }

    fn set_timeout(&self, f: MemoryTimeoutFn, ms: i64) -> MemoryTimer {
        let mut w = self.0.lock();
        let id = w.id();
        let at = w.now + ms;
        w.timeouts.push(Timeout {
            id,
            f: Some(f),
            at,
            cleared: false,
        });
        MemoryTimer(id)
    }

    fn clear_timeout(&self, handle: MemoryTimer) {
        for t in self.0.lock().timeouts.iter_mut() {
            if t.id == handle.0 {
                t.cleared = true;
            }
        }
    }

    fn pid(&self) -> u32 {
        OWN
    }

    fn parent_pid(&self) -> u32 {
        8000
    }

    fn windows_dir(&self) -> String {
        "C:\\Windows".to_string()
    }

    fn on_log(&self, level: MemoryLogLevel, line: &str) {
        self.0.lock().logs.push((level, line.to_string()));
    }
}

fn service(w: &W) -> Arc<MemoryService> {
    let helper_world = w.clone();
    let tier_world = w.clone();
    Arc::new(create_memory_service(MemoryServiceDeps {
        settings: Arc::new(FakeSettings(w.clone())),
        events: Arc::new(FakeEvents(w.clone())),
        log: Logger::silent(),
        launcher: Arc::new(FakeLauncher(w.clone())),
        library: Arc::new(FakeLibrary),
        native: Arc::new(FakeNative(w.clone())),
        helper: Arc::new(move || {
            let w = helper_world.clone();
            async move {
                let gate = w.lock().helper_gate.clone();
                wait(gate).await;
                let helper = w.lock().helper.clone();
                helper
            }
            .boxed()
        }),
        system_tier: Arc::new(move || tier_world.lock().tier),
        own_names: None,
        io: Some(Arc::new(FakeIo(w.clone()))),
    }))
}

fn set_enabled(w: &W, on: bool) {
    let (settings, listeners): (Settings, Vec<SettingsListenerFn>) = {
        let mut w = w.lock();
        w.settings.performance.memory.enabled = on;
        (
            w.settings.clone(),
            w.settings_listeners
                .iter()
                .map(|(_, l)| l.clone())
                .collect(),
        )
    };
    for l in listeners {
        l(&settings);
    }
}

fn statuses(w: &W) -> Vec<MemoryStatus> {
    w.lock()
        .events
        .iter()
        .filter_map(|event| match event {
            PlayOutEvent::MemoryStatus(status) => Some(status.clone()),
            _ => None,
        })
        .collect()
}

fn logged(w: &W, level: MemoryLogLevel) -> Vec<String> {
    w.lock()
        .logs
        .iter()
        .filter(|(of, _)| *of == level)
        .map(|(_, line)| line.clone())
        .collect()
}

fn last_info(w: &W) -> String {
    logged(w, MemoryLogLevel::Info).pop().expect("an info line")
}

fn trims(w: &W) -> Vec<(Vec<i64>, bool)> {
    w.lock().trims.clone()
}

fn helper_calls(w: &W) -> Vec<(Vec<i64>, bool, f64)> {
    w.lock().helper_calls.clone()
}

fn pids(list: &[u32]) -> Vec<i64> {
    list.iter().map(|&pid| i64::from(pid)).collect()
}

/// `{ pids, shell }` of one trim.
fn trim(list: &[u32], shell: bool) -> (Vec<i64>, bool) {
    (pids(list), shell)
}

fn last(s: &MemoryService) -> MemoryPassResult {
    s.status().last.expect("a pass result")
}

async fn free_now(s: &MemoryService) -> MemoryStatus {
    s.free_now().await.expect("the service runs")
}

async fn free_now_last(s: &MemoryService) -> MemoryPassResult {
    free_now(s).await.last.expect("a pass result")
}

/// Presses the button without waiting for the pass (TS: the promise of `s.freeNow()`, awaited later).
fn press(s: &Arc<MemoryService>) -> tokio::task::JoinHandle<MemoryStatus> {
    let s = s.clone();
    tokio::spawn(async move { free_now(&s).await })
}

fn running_g1(w: &W, game_procs: &[u32]) {
    let mut w = w.lock();
    w.running = Some("g1".to_string());
    w.game_procs = game_procs.to_vec();
}

// describe('memory service: when a pass runs')

#[tokio::test]
async fn is_off_by_default_and_does_nothing_then_no_sampler_no_pass_for_low_memory_or_a_game() {
    let w = world();
    w.lock().settings = default_settings();
    assert!(!w.lock().settings.performance.memory.enabled);
    let s = service(&w);
    s.start();
    assert_eq!(w.lock().intervals.len(), 0);
    w.lock().available_mb = 500.0;
    session_started(&w);
    w.lock().now += SESSION_DELAY_MS + 100;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    let status = s.status();
    assert!(!status.enabled);
    assert!(!status.running);
    assert_eq!(status.last, None);
}

#[tokio::test]
async fn does_nothing_before_start_a_mock_run_never_starts_it() {
    let w = world();
    let s = service(&w);
    assert_eq!(w.lock().intervals.len(), 0);
    assert_eq!(w.lock().listeners.len(), 0);
    let err = s.free_now().await.expect_err("not started");
    assert_eq!(err.to_string(), not_running_message());
    assert_eq!(trims(&w).len(), 0);
}

#[tokio::test]
async fn samples_every_30_s_and_runs_a_pass_only_when_available_memory_is_low() {
    let w = world();
    let s = service(&w);
    s.start();
    assert_eq!(
        w.lock().intervals.iter().map(|i| i.ms).collect::<Vec<_>>(),
        vec![SAMPLE_MS]
    );
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);

    {
        let mut w = w.lock();
        w.available_mb = 1500.0;
        w.after_trim_mb = 3400.0;
    }
    sample(&w);
    settle().await;
    // No game session: halo.exe is just another background program here.
    assert_eq!(trims(&w), vec![trim(&[GAME, DISCORD, CHROME], false)]);
    let r = last(&s);
    assert_eq!(r.reason, MemoryPassReason::Pressure);
    assert_eq!(r.tier, MemoryTier::User);
    assert_eq!(r.before_available_mb, 1500.0);
    assert_eq!(r.after_available_mb, 3400.0);
    assert_eq!(r.freed_mb, 1900.0);
    assert_eq!(r.trimmed, 3);
    assert_eq!(r.denied, 2);
    // System, PlayOut twice, explorer, MsMpEng, and the one the C# left alone.
    assert_eq!(r.skipped, 6);
    assert_eq!(r.steps, only_working_sets(done()));
    let infos = logged(&w, MemoryLogLevel::Info);
    assert_eq!(infos.len(), 1);
    assert_eq!(
        infos[0],
        "memory: pressure pass (user) freed 1900 MB (1500 -> 3400 MB available), trimmed 3, skipped 6, denied 2; workingSets done"
    );
}

#[tokio::test]
async fn waits_for_the_cooldown_before_the_next_pass_however_low_memory_stays() {
    let w = world();
    let s = service(&w);
    s.start();
    {
        let mut w = w.lock();
        w.available_mb = 1500.0;
        w.after_trim_mb = 2000.0;
    }
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);
    w.lock().available_mb = 1500.0;
    let mut t = SAMPLE_MS;
    while t < COOLDOWN_MS - SETTLE_MS {
        w.lock().now += SAMPLE_MS;
        sample(&w);
        settle().await;
        t += SAMPLE_MS;
    }
    assert_eq!(trims(&w).len(), 1);
    w.lock().now += SAMPLE_MS;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 2);
}

#[tokio::test]
async fn runs_one_pass_a_short_while_after_a_game_starts_never_touching_the_game() {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[GAME]);
    session_started(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    w.lock().now += SESSION_DELAY_MS - 1_000;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    w.lock().now += 1_100;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w), vec![trim(&[DISCORD, CHROME], false)]);
    assert_eq!(last(&s).reason, MemoryPassReason::Session);
    // One pass: later samples with enough memory do nothing.
    w.lock().now += SAMPLE_MS;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);
}

#[tokio::test]
async fn forgets_the_game_start_pass_when_the_game_ends_first() {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[GAME]);
    session_started(&w);
    w.lock().running = None;
    session_ended(&w);
    w.lock().now += SESSION_DELAY_MS + 100;
    fire_timeouts(&w);
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
}

#[tokio::test]
async fn trims_nothing_while_the_running_games_processes_are_not_known_and_tries_the_game_pass_again(
) {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[]);
    session_started(&w);
    w.lock().now += SESSION_DELAY_MS + 100;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    // Not a pass: no result, no cooldown.
    assert_eq!(s.status().last, None);
    // The game's process is there now: the pass that waited for it runs.
    w.lock().game_procs = vec![GAME];
    w.lock().now += SESSION_DELAY_MS + 100;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w), vec![trim(&[DISCORD, CHROME], false)]);

    // The button says why when it could not do anything.
    w.lock().game_procs = Vec::new();
    let r = free_now_last(&s).await;
    assert_eq!(r.error, Some(game_unknown_message()));
    assert_eq!(r.freed_mb, 0.0);
    assert_eq!(r.trimmed, 0);
    assert_eq!(trims(&w).len(), 1);
}

#[tokio::test]
async fn trims_nothing_when_the_window_in_front_cannot_be_read_and_does_not_ask_again_at_every_sample(
) {
    let w = world();
    // PORT-NOTE: the TS also ran this with a foreground() that rejects ('throws'). NativeOps::foreground cannot
    // fail here (it answers None instead, by its type), so that case is the 'null' one.
    for how in ["null", "pid 0", "pid 4"] {
        {
            let mut w = w.lock();
            w.trims.clear();
            w.events.clear();
            w.foreground_reads = 0;
            w.now += 60 * 60_000;
            w.foreground_pid = match how {
                "pid 0" => Some(0),
                "pid 4" => Some(4),
                _ => None,
            };
        }
        let system = helper(&w);
        {
            let mut w = w.lock();
            w.helper = system;
            w.helper_calls.clear();
        }
        let s = service(&w);
        s.start();
        w.lock().available_mb = 1500.0;
        sample(&w);
        settle().await;
        // Chrome could be the program in use, or a game PlayOut does not track: nobody is trimmed, by either tier.
        assert_eq!(trims(&w).len(), 0, "{how}");
        assert_eq!(helper_calls(&w).len(), 0, "{how}");
        assert_eq!(w.lock().foreground_reads, 1, "{how}");
        // Not a pass: no result, and the UI is told nothing (no "running" flicker).
        assert_eq!(s.status().last, None, "{how}");
        assert_eq!(statuses(&w).len(), 0, "{how}");
        let mut t = SAMPLE_MS;
        while t < SKIP_BACKOFF_MS {
            w.lock().now += SAMPLE_MS;
            sample(&w);
            settle().await;
            t += SAMPLE_MS;
        }
        assert_eq!(w.lock().foreground_reads, 1, "{how}");
        assert_eq!(statuses(&w).len(), 0, "{how}");
        // The button says why it could do nothing.
        let r = free_now_last(&s).await;
        assert_eq!(r.error, Some(foreground_unknown_message()), "{how}");
        assert_eq!(r.freed_mb, 0.0, "{how}");
        assert_eq!(r.trimmed, 0, "{how}");
        assert_eq!(
            r.steps.working_sets.state,
            MemoryStepState::Skipped,
            "{how}"
        );
        assert_eq!(trims(&w).len(), 0, "{how}");
        assert_eq!(helper_calls(&w).len(), 0, "{how}");
        // Readable again: the pass runs, leaving the program in front alone.
        {
            let mut w = w.lock();
            w.foreground_pid = Some(i64::from(CHROME));
            w.helper = None;
            w.available_mb = 1500.0;
        }
        free_now(&s).await;
        assert_eq!(trims(&w), vec![trim(&[GAME, DISCORD], false)], "{how}");
        s.dispose().await;
    }
}

#[tokio::test]
async fn backs_off_a_pass_for_low_memory_that_cannot_tell_the_game_apart_without_telling_the_ui() {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[]);
    w.lock().available_mb = 1500.0;
    sample(&w);
    settle().await;
    assert_eq!(w.lock().list_reads, 1);
    let mut t = SAMPLE_MS;
    while t < SKIP_BACKOFF_MS {
        w.lock().now += SAMPLE_MS;
        sample(&w);
        settle().await;
        t += SAMPLE_MS;
    }
    // Not a full process list read every 30 s for as long as memory stays low.
    assert_eq!(w.lock().list_reads, 1);
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(statuses(&w).len(), 0);
    let status = s.status();
    assert!(!status.running);
    assert_eq!(status.last, None);
    w.lock().now += SAMPLE_MS;
    sample(&w);
    settle().await;
    assert_eq!(w.lock().list_reads, 2);
    // The game's processes are known now: the next try is a real pass, shown as one.
    w.lock().game_procs = vec![GAME];
    w.lock().now += SKIP_BACKOFF_MS;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w), vec![trim(&[DISCORD, CHROME], false)]);
    assert_eq!(
        statuses(&w).iter().map(|x| x.running).collect::<Vec<_>>(),
        vec![true, false]
    );
}

#[tokio::test]
async fn tells_both_tiers_when_the_process_list_was_read_so_a_reused_process_id_is_never_trimmed() {
    let w = world();
    let s = service(&w);
    s.start();
    let asked = w.lock().now;
    free_now(&s).await;
    // The list may be up to 2 s old: nothing created after that moment is touched.
    assert_eq!(w.lock().cutoffs, vec![asked - 2_000]);
    let system = helper(&w);
    w.lock().helper = system;
    let again = w.lock().now;
    free_now(&s).await;
    assert_eq!(w.lock().cutoffs, vec![asked - 2_000, again - 2_000]);
}

#[tokio::test]
async fn lets_explorer_through_only_with_the_game_in_front() {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[GAME]);
    w.lock().foreground_pid = Some(i64::from(GAME));
    free_now(&s).await;
    assert_eq!(trims(&w).last(), Some(&trim(&[DISCORD, CHROME, 700], true)));
    w.lock().foreground_pid = Some(i64::from(CHROME));
    free_now(&s).await;
    assert_eq!(trims(&w).last(), Some(&trim(&[DISCORD], false)));
}

#[tokio::test]
async fn runs_a_pass_at_once_from_the_button_also_with_the_setting_off_with_every_exclusion() {
    let w = world();
    set_enabled(&w, false);
    let s = service(&w);
    s.start();
    w.lock().after_trim_mb = 8.0 * GB + 640.0;
    let status = free_now(&s).await;
    assert_eq!(trims(&w), vec![trim(&[GAME, DISCORD, CHROME], false)]);
    assert!(!status.enabled);
    assert!(!status.running);
    let r = status.last.expect("a pass result");
    assert_eq!(r.reason, MemoryPassReason::Manual);
    assert_eq!(r.freed_mb, 640.0);
    assert_eq!(r.tier, MemoryTier::User);
    // new Date(world.now).toISOString()
    let now = w.lock().now;
    assert_eq!(
        r.at,
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now)
            .expect("a time")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    );
    // 'memory:status' told the UI: running, then the result.
    assert_eq!(
        statuses(&w).iter().map(|x| x.running).collect::<Vec<_>>(),
        vec![true, false]
    );
}

#[tokio::test]
async fn trims_nothing_when_the_setting_is_turned_off_while_the_helper_is_still_being_asked() {
    let w = world();
    for tier in ["user", "system"] {
        let held = gate();
        let system = if tier == "system" { helper(&w) } else { None };
        {
            let mut w = w.lock();
            w.helper_gate = Some(held.clone());
            w.helper = system;
            w.trims.clear();
            w.helper_calls.clear();
            w.events.clear();
            w.list_reads = 0;
        }
        set_enabled(&w, true);
        let s = service(&w);
        s.start();
        w.lock().available_mb = 1500.0;
        sample(&w);
        settle().await;
        // Nothing is read to decide from before the helper has answered.
        assert_eq!(w.lock().list_reads, 0, "{tier}");
        set_enabled(&w, false);
        release(&held);
        settle().await;
        assert_eq!(w.lock().list_reads, 0, "{tier}");
        assert_eq!(trims(&w).len(), 0, "{tier}");
        assert_eq!(helper_calls(&w).len(), 0, "{tier}");
        // Not a pass: no result, never shown as running.
        let status = s.status();
        assert!(!status.enabled, "{tier}");
        assert!(!status.running, "{tier}");
        assert_eq!(status.last, None, "{tier}");
        assert!(!statuses(&w).iter().any(|x| x.running), "{tier}");
        assert!(logged(&w, MemoryLogLevel::Warn).is_empty(), "{tier}");
        // The button is the one thing that runs with the setting off.
        w.lock().helper_gate = None;
        free_now(&s).await;
        assert_eq!(trims(&w).len() + helper_calls(&w).len(), 1, "{tier}");
        s.dispose().await;
    }
}

#[tokio::test]
async fn reads_the_window_in_front_after_the_helper_has_answered_not_before() {
    let w = world();
    let held = gate();
    w.lock().helper_gate = Some(held.clone());
    let s = service(&w);
    s.start();
    let pressed = press(&s);
    settle().await;
    // The user switches to the browser while the helper is still being found.
    let asked = {
        let mut w = w.lock();
        w.foreground_pid = Some(i64::from(CHROME));
        w.now += 4_000;
        w.now
    };
    release(&held);
    pressed.await.expect("the press");
    assert_eq!(trims(&w), vec![trim(&[GAME, DISCORD], false)]);
    assert_eq!(w.lock().cutoffs, vec![asked - 2_000]);
}

#[tokio::test]
async fn trims_nothing_when_the_window_in_front_belongs_to_a_process_the_list_does_not_have() {
    let w = world();
    // Started after the (reused) list was read: its image name, and so its other processes, are not known.
    let system = helper(&w);
    {
        let mut w = w.lock();
        w.foreground_pid = Some(7777);
        w.helper = system;
    }
    let s = service(&w);
    s.start();
    w.lock().available_mb = 1500.0;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(helper_calls(&w).len(), 0);
    assert_eq!(s.status().last, None);
    let r = free_now_last(&s).await;
    assert_eq!(r.error, Some(foreground_unknown_message()));
    assert_eq!(r.trimmed, 0);
    assert_eq!(r.steps.working_sets.state, MemoryStepState::Skipped);
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(helper_calls(&w).len(), 0);
}

#[tokio::test]
async fn does_not_count_a_press_of_the_button_that_did_nothing_as_a_pass() {
    let w = world();
    let s = service(&w);
    s.start();
    running_g1(&w, &[]);
    session_started(&w);
    w.lock().now += 5_000;
    let r = free_now_last(&s).await;
    assert_eq!(r.reason, MemoryPassReason::Manual);
    assert_eq!(r.error, Some(game_unknown_message()));
    assert_eq!(r.trimmed, 0);
    assert_eq!(trims(&w).len(), 0);
    // The game's own pass still runs when it is due (the press is not "a pass a moment ago").
    w.lock().game_procs = vec![GAME];
    w.lock().now += SESSION_DELAY_MS - 5_000 + 100;
    fire_timeouts(&w);
    settle().await;
    assert_eq!(trims(&w), vec![trim(&[DISCORD, CHROME], false)]);
    assert_eq!(last(&s).reason, MemoryPassReason::Session);
    s.dispose().await;

    // Nor does it hold back a pass for low memory (no cooldown for a pass that never started).
    {
        let mut w = w.lock();
        w.trims.clear();
        w.game_procs = Vec::new();
        w.foreground_pid = None;
        w.running = None;
    }
    let again = service(&w);
    again.start();
    assert_eq!(
        free_now_last(&again).await.error,
        Some(foreground_unknown_message())
    );
    w.lock().list = Vec::new();
    assert_eq!(
        free_now_last(&again).await.error.as_deref(),
        Some("The running programs could not be read.")
    );
    {
        let mut w = w.lock();
        w.list = list();
        w.foreground_pid = Some(i64::from(OWN));
        w.available_mb = 1500.0;
        w.now += SAMPLE_MS;
    }
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);
    assert_eq!(last(&again).reason, MemoryPassReason::Pressure);
}

#[tokio::test]
async fn never_reports_a_negative_amount_freed() {
    let w = world();
    let s = service(&w);
    s.start();
    w.lock().after_trim_mb = 7.0 * GB;
    let r = free_now_last(&s).await;
    assert_eq!(r.freed_mb, 0.0);
    assert_eq!(r.after_available_mb, 7.0 * GB);
}

// describe('memory service: one pass at a time')

#[tokio::test]
async fn joins_a_running_pass_instead_of_starting_a_second_one() {
    let w = world();
    let held = gate();
    w.lock().gate = Some(held.clone());
    let s = service(&w);
    s.start();
    let first = press(&s);
    settle().await;
    assert!(s.status().running);
    let second = press(&s);
    // The sampler finds memory low meanwhile: still one pass.
    w.lock().available_mb = 1000.0;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);
    release(&held);
    let a = first.await.expect("the first press");
    let b = second.await.expect("the second press");
    assert_eq!(a.last, b.last);
    assert_eq!(trims(&w).len(), 1);
    assert!(!s.status().running);
}

#[tokio::test]
async fn gives_up_on_a_pass_that_does_not_end_and_can_run_again_afterwards() {
    let w = world();
    let held = gate();
    w.lock().gate = Some(held.clone());
    let s = service(&w);
    s.start();
    let stuck = press(&s);
    settle().await;
    w.lock().now += PASS_TIMEOUT_MS;
    fire_timeouts(&w);
    let status = stuck.await.expect("the press");
    assert!(!status.running);
    let r = status.last.expect("a pass result");
    assert_eq!(
        r.error.as_deref(),
        Some("The memory cleanup did not finish in time.")
    );
    assert_eq!(r.freed_mb, 0.0);
    assert_eq!(r.steps.working_sets.state, MemoryStepState::Failed);
    assert!(!logged(&w, MemoryLogLevel::Warn).is_empty());
    // The trim it gave up on is still going: no second one starts on top of it, from the button or the sampler.
    let r = free_now_last(&s).await;
    assert_eq!(r.error, Some(still_finishing_message()));
    assert_eq!(r.trimmed, 0);
    {
        let mut w = w.lock();
        w.available_mb = 1000.0;
        w.now += 60 * 60_000;
    }
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);
    // The stuck trim ending late changes nothing and is not an unhandled failure.
    release(&held);
    settle().await;
    {
        let mut w = w.lock();
        w.gate = None;
        w.now += COOLDOWN_MS;
    }
    assert_eq!(free_now_last(&s).await.error, None);
}

#[tokio::test]
async fn starts_no_trim_of_its_own_for_a_pass_it_gave_up_on_while_the_helper_was_still_at_it() {
    let w = world();
    let held = gate();
    // The helper ends after the pass timed out, with an ordinary failure that would otherwise mean "trim yourself".
    let failing = helper_with(&w, HelperAnswer::Fails("Unknown request.".to_string()));
    {
        let mut w = w.lock();
        w.gate = Some(held.clone());
        w.helper = failing;
    }
    let s = service(&w);
    s.start();
    let stuck = press(&s);
    settle().await;
    w.lock().now += PASS_TIMEOUT_MS;
    fire_timeouts(&w);
    assert_eq!(
        stuck
            .await
            .expect("the press")
            .last
            .and_then(|r| r.error)
            .as_deref(),
        Some("The memory cleanup did not finish in time.")
    );
    release(&held);
    settle().await;
    assert_eq!(helper_calls(&w).len(), 1);
    assert_eq!(trims(&w).len(), 0);
    // It has really ended now: the next pass runs.
    {
        let mut w = w.lock();
        w.gate = None;
        w.helper = None;
    }
    assert_eq!(free_now_last(&s).await.error, None);
    assert_eq!(trims(&w).len(), 1);
}

#[tokio::test]
async fn reports_a_process_list_that_could_not_be_read_instead_of_trimming_blindly() {
    let w = world();
    w.lock().list = Vec::new();
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    assert_eq!(
        r.error.as_deref(),
        Some("The running programs could not be read.")
    );
    assert_eq!(trims(&w).len(), 0);
}

#[tokio::test]
async fn runs_nothing_while_the_pc_sleeps_and_stops_for_good_on_dispose() {
    let w = world();
    let s = service(&w);
    s.start();
    s.suspend();
    w.lock().available_mb = 1000.0;
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 0);
    let err = s.free_now().await.expect_err("asleep");
    assert_eq!(err.to_string(), not_running_message());
    s.resume();
    sample(&w);
    settle().await;
    assert_eq!(trims(&w).len(), 1);

    s.dispose().await;
    assert!(w.lock().intervals.iter().all(|i| i.cleared));
    assert!(w.lock().listeners.is_empty());
    assert!(w.lock().settings_listeners.is_empty());
    let err = s.free_now().await.expect_err("disposed");
    assert_eq!(err.to_string(), not_running_message());
    s.start();
    assert_eq!(w.lock().intervals.iter().filter(|i| !i.cleared).count(), 0);
}

#[tokio::test]
async fn does_not_wait_on_a_stuck_pass_for_longer_than_a_moment_when_disposed() {
    let w = world();
    // Never released.
    w.lock().gate = Some(gate());
    let s = service(&w);
    s.start();
    let stuck = press(&s);
    settle().await;
    s.dispose().await;
    // No status is sent after dispose.
    let sent = statuses(&w).len();
    w.lock().now += PASS_TIMEOUT_MS;
    fire_timeouts(&w);
    stuck.await.expect("the press");
    assert_eq!(statuses(&w).len(), sent);
}

#[tokio::test]
async fn starts_and_stops_the_sampler_with_the_setting() {
    let w = world();
    set_enabled(&w, false);
    let s = service(&w);
    s.start();
    assert_eq!(w.lock().intervals.len(), 0);
    set_enabled(&w, true);
    assert_eq!(w.lock().intervals.iter().filter(|i| !i.cleared).count(), 1);
    assert!(statuses(&w).last().expect("a status").enabled);
    set_enabled(&w, false);
    assert_eq!(w.lock().intervals.iter().filter(|i| !i.cleared).count(), 0);
    assert!(!statuses(&w).last().expect("a status").enabled);
}

// describe('memory service: the two tiers')

#[tokio::test]
async fn has_the_power_helper_do_the_whole_pass_when_it_is_ready() {
    let w = world();
    let system = helper(&w);
    {
        let mut w = w.lock();
        w.helper = system;
        w.tier = MemorySystemTier::Ready;
        w.after_trim_mb = 8.0 * GB + 1843.0;
    }
    let s = service(&w);
    s.start();
    let status = free_now(&s).await;
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(
        helper_calls(&w),
        vec![(pids(&[GAME, DISCORD, CHROME]), false, 1229.0)]
    );
    assert_eq!(status.system_wide, MemorySystemTier::Ready);
    let r = status.last.expect("a pass result");
    assert_eq!(r.tier, MemoryTier::System);
    assert_eq!(r.freed_mb, 1843.0);
    assert_eq!(r.trimmed, 40);
    assert_eq!(r.denied, 3);
    // Five left alone here, one by the helper's own check, one gone since the list.
    assert_eq!(r.skipped, 7);
    assert_eq!(r.steps, system_result().steps);
    assert!(last_info(&w).contains(
        "workingSets done, modifiedList done, lowPriorityStandby done, standby skipped (enough memory is free), combine failed (this Windows version does not support it)"
    ));
}

#[tokio::test]
async fn reports_how_long_each_step_and_the_whole_cleanup_took_as_the_helper_measured_it() {
    let w = world();
    let system = helper_with(
        &w,
        HelperAnswer::Result(HelperMemoryResult {
            counts: TrimCounts {
                trimmed: 131,
                denied: 2,
                skipped: 0,
                gone: 0,
                ms: None,
            },
            steps: MemoryPassSteps {
                working_sets: step(MemoryStepState::Done, None, Some(412)),
                modified_list: Some(step(MemoryStepState::Done, None, Some(1830))),
                low_priority_standby: Some(step(MemoryStepState::Done, None, Some(95))),
                standby: Some(step(
                    MemoryStepState::Skipped,
                    Some("enough memory is free"),
                    None,
                )),
                combine: Some(step(
                    MemoryStepState::Failed,
                    Some("not supported"),
                    Some(3),
                )),
            },
            total_ms: Some(4547),
        }),
    );
    {
        let mut w = w.lock();
        w.helper = system;
        w.tier = MemorySystemTier::Ready;
    }
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    // The helper's own time: the wait before memory is read again is not in it.
    assert_eq!(r.tier, MemoryTier::System);
    assert_eq!(r.duration_ms, Some(4547));
    assert_eq!(
        r.steps.working_sets,
        step(MemoryStepState::Done, None, Some(412))
    );
    assert_eq!(
        r.steps.standby,
        Some(step(
            MemoryStepState::Skipped,
            Some("enough memory is free"),
            None
        ))
    );
    assert!(
        last_info(&w).ends_with(
            "; workingSets done (412 ms), modifiedList done (1830 ms), lowPriorityStandby done (95 ms), standby skipped (enough memory is free), combine failed (not supported, 3 ms); took 4547 ms"
        ),
        "{}",
        last_info(&w)
    );
}

#[tokio::test]
async fn leaves_the_times_out_when_the_helper_did_not_report_them() {
    let w = world();
    let system = helper(&w);
    {
        let mut w = w.lock();
        w.helper = system;
        w.tier = MemorySystemTier::Ready;
    }
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    assert_eq!(r.duration_ms, None);
    // not.toHaveProperty('durationMs')
    assert!(serde_json::to_value(&r)
        .expect("JSON")
        .get("durationMs")
        .is_none());
    assert_eq!(r.steps, system_result().steps);
    // not.toMatch(/\d ms\)|took/)
    let line = last_info(&w);
    assert!(
        !regex::Regex::new(r"\d ms\)|took").unwrap().is_match(&line),
        "{line}"
    );
}

#[tokio::test]
async fn times_playouts_own_trim_when_it_does_the_pass_and_says_nothing_when_the_time_is_unknown() {
    let w = world();
    w.lock().trim_ms = Some(87);
    let s = service(&w);
    s.start();
    let timed = free_now_last(&s).await;
    assert_eq!(timed.tier, MemoryTier::User);
    assert_eq!(timed.duration_ms, Some(87));
    assert_eq!(
        timed.steps,
        only_working_sets(step(MemoryStepState::Done, None, Some(87)))
    );
    assert!(
        last_info(&w).ends_with("; workingSets done (87 ms); took 87 ms"),
        "{}",
        last_info(&w)
    );
    w.lock().trim_ms = None;
    let untimed = free_now_last(&s).await;
    assert_eq!(untimed.duration_ms, None);
    assert_eq!(untimed.steps, only_working_sets(done()));
    assert!(
        last_info(&w).ends_with("; workingSets done"),
        "{}",
        last_info(&w)
    );
}

#[tokio::test]
async fn does_not_trim_on_top_of_a_helper_that_is_or_may_still_be_running_a_cleanup() {
    let w = world();
    // Busy with an earlier cleanup, or the one just started was lost or did not end in time (helper_client.rs).
    let busy = helper_with(
        &w,
        HelperAnswer::Busy("The memory cleanup did not finish in time".to_string()),
    );
    w.lock().helper = busy;
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    assert_eq!(helper_calls(&w).len(), 1);
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(r.error, Some(helper_busy_message()));
    assert_eq!(r.freed_mb, 0.0);
    assert_eq!(r.trimmed, 0);
    assert_eq!(r.steps.working_sets.state, MemoryStepState::Failed);
    // A failed pass counts for the cooldown: the helper is not asked again at the next sample.
    {
        let mut w = w.lock();
        w.available_mb = 1500.0;
        w.now += SAMPLE_MS;
    }
    sample(&w);
    settle().await;
    assert_eq!(helper_calls(&w).len(), 1);
}

/// A helper that fails only after HELPER_FALLBACK_WITHIN_MS.
struct LateHelper(W);

#[async_trait]
impl MemoryHelper for LateHelper {
    async fn memory_trim(
        &self,
        _pids: &[i64],
        _options: &MemoryTrimOptions,
        _timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        let mut w = self.0.lock();
        w.helper_calls.push((Vec::new(), false, 0.0));
        w.now += HELPER_FALLBACK_WITHIN_MS + 1;
        Err(anyhow!("The power helper did not answer"))
    }
}

#[tokio::test]
async fn does_not_trim_by_itself_either_when_the_helper_fails_late_it_may_have_started_and_the_list_is_old(
) {
    let w = world();
    let late: Arc<dyn MemoryHelper> = Arc::new(LateHelper(w.clone()));
    w.lock().helper = Some(late);
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    assert_eq!(trims(&w).len(), 0);
    assert_eq!(r.error.as_deref(), Some("The power helper did not answer"));
    assert_eq!(r.trimmed, 0);
}

#[tokio::test]
async fn drops_the_whole_standby_cache_at_most_once_while_memory_stays_low() {
    let w = world();
    let mut result = system_result();
    result.steps.standby = Some(done());
    let purging = helper_with(&w, HelperAnswer::Result(result));
    w.lock().helper = purging;
    let s = service(&w);
    s.start();
    let purges = |w: &W| -> Vec<f64> { helper_calls(w).iter().map(|c| c.2).collect() };
    {
        let mut w = w.lock();
        w.available_mb = 1000.0;
        w.after_trim_mb = 1300.0;
    }
    sample(&w);
    settle().await;
    assert_eq!(purges(&w), vec![1229.0]);
    // Still low after the cooldown: another pass, but the game's file cache is not thrown away again.
    {
        let mut w = w.lock();
        w.available_mb = 1000.0;
        w.now += COOLDOWN_MS;
    }
    sample(&w);
    settle().await;
    assert_eq!(purges(&w), vec![1229.0, 0.0]);
    // The button is the user's own decision: it may.
    free_now(&s).await;
    assert_eq!(purges(&w), vec![1229.0, 0.0, 1229.0]);
}

#[tokio::test]
async fn never_asks_for_the_whole_standby_cache_to_be_dropped_at_a_games_start() {
    let w = world();
    let system = helper(&w);
    w.lock().helper = system;
    let s = service(&w);
    s.start();
    running_g1(&w, &[GAME]);
    session_started(&w);
    w.lock().now += SESSION_DELAY_MS + 100;
    fire_timeouts(&w);
    settle().await;
    // The game has just filled the cache with its own files, and dropping it frees no available memory.
    assert_eq!(
        helper_calls(&w),
        vec![(pids(&[DISCORD, CHROME]), false, 0.0)]
    );
}

#[tokio::test]
async fn trims_this_users_programs_itself_when_the_helper_refuses_at_once_or_is_not_there() {
    let w = world();
    let refusing = helper_with(&w, HelperAnswer::Fails("Unknown request.".to_string()));
    w.lock().helper = refusing;
    let s = service(&w);
    s.start();
    let r = free_now_last(&s).await;
    assert_eq!(helper_calls(&w).len(), 1);
    assert_eq!(trims(&w), vec![trim(&[GAME, DISCORD, CHROME], false)]);
    assert_eq!(r.tier, MemoryTier::User);
    assert_eq!(r.steps.working_sets.state, MemoryStepState::Done);
    assert_eq!(r.error, None);
    assert!(logged(&w, MemoryLogLevel::Warn)
        .contains(&"memory: the power helper's cleanup failed: Unknown request.".to_string()));
}

#[tokio::test]
async fn tells_the_ui_when_the_helper_appears_or_goes() {
    let w = world();
    let s = service(&w);
    s.start();
    settle().await;
    let before = statuses(&w).len();
    performance_status(&w);
    assert_eq!(statuses(&w).len(), before);
    w.lock().tier = MemorySystemTier::Ready;
    performance_status(&w);
    assert_eq!(
        statuses(&w).last().expect("a status").system_wide,
        MemorySystemTier::Ready
    );
    w.lock().tier = MemorySystemTier::Outdated;
    performance_status(&w);
    assert_eq!(
        statuses(&w).last().expect("a status").system_wide,
        MemorySystemTier::Outdated
    );
}

// PORT-NOTE: added. The TS tests replaced every timer; the real ones are Node's there and this file's own code here.
#[tokio::test(start_paused = true)]
async fn the_real_timers_also_run_when_set_outside_the_runtime_and_stop_when_cleared() {
    let io = Arc::new(DefaultMemoryIo::new());
    let ticks = Arc::new(AtomicUsize::new(0));
    let fired = Arc::new(AtomicUsize::new(0));
    // A plain thread, as a settings listener may be called on.
    let interval = std::thread::spawn({
        let (io, ticks, fired) = (io.clone(), ticks.clone(), fired.clone());
        move || {
            let interval = io.set_interval(
                Arc::new(move || {
                    ticks.fetch_add(1, Ordering::SeqCst);
                }),
                1_000,
            );
            let once = fired.clone();
            io.set_timeout(
                Box::new(move || {
                    once.fetch_add(1, Ordering::SeqCst);
                }),
                1_500,
            );
            let cancelled = io.set_timeout(
                Box::new(move || {
                    fired.fetch_add(100, Ordering::SeqCst);
                }),
                1_500,
            );
            io.clear_timeout(cancelled);
            interval
        }
    })
    .join()
    .expect("the thread");
    tokio::time::sleep(Duration::from_millis(3_500)).await;
    assert_eq!(ticks.load(Ordering::SeqCst), 3);
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    io.clear_interval(interval);
    tokio::time::sleep(Duration::from_millis(5_000)).await;
    assert_eq!(ticks.load(Ordering::SeqCst), 3);
}

// describe('log text')

#[test]
fn names_each_step_with_its_state_and_why() {
    assert_eq!(
        steps_text(&system_result().steps),
        "workingSets done, modifiedList done, lowPriorityStandby done, standby skipped (enough memory is free), combine failed (this Windows version does not support it)"
    );
    assert_eq!(
        pass_log_line(&MemoryPassResult {
            at: "2026-11-22T10:00:00.000Z".to_string(),
            reason: MemoryPassReason::Manual,
            tier: MemoryTier::User,
            before_available_mb: 100.0,
            after_available_mb: 100.0,
            freed_mb: 0.0,
            trimmed: 0,
            skipped: 0,
            denied: 0,
            steps: only_working_sets(step(MemoryStepState::Failed, Some("x"), None)),
            duration_ms: None,
            error: Some("x".to_string()),
        }),
        "memory: manual pass (user) freed 0 MB (100 -> 100 MB available), trimmed 0, skipped 0, denied 0; workingSets failed (x); x"
    );
}

#[test]
fn adds_how_long_each_step_and_the_whole_cleanup_took_when_that_is_known() {
    let result = MemoryPassResult {
        at: "2026-11-22T10:00:00.000Z".to_string(),
        reason: MemoryPassReason::Manual,
        tier: MemoryTier::System,
        before_available_mb: 13120.0,
        after_available_mb: 21331.0,
        freed_mb: 8211.0,
        trimmed: 131,
        skipped: 210,
        denied: 2,
        steps: MemoryPassSteps {
            working_sets: step(MemoryStepState::Done, None, Some(412)),
            modified_list: Some(step(MemoryStepState::Done, None, Some(1830))),
            low_priority_standby: Some(step(MemoryStepState::Done, None, Some(0))),
            standby: Some(step(
                MemoryStepState::Skipped,
                Some("enough memory is free"),
                None,
            )),
            combine: Some(step(
                MemoryStepState::Failed,
                Some("access denied"),
                Some(2210),
            )),
        },
        duration_ms: Some(4547),
        error: None,
    };
    assert_eq!(
        pass_log_line(&result),
        "memory: manual pass (system) freed 8211 MB (13120 -> 21331 MB available), trimmed 131, skipped 210, denied 2; workingSets done (412 ms), modifiedList done (1830 ms), lowPriorityStandby done (0 ms), standby skipped (enough memory is free), combine failed (access denied, 2210 ms); took 4547 ms"
    );
    // A failure still comes last.
    assert!(pass_log_line(&MemoryPassResult {
        duration_ms: Some(0),
        error: Some("x".to_string()),
        ..result
    })
    .ends_with("; took 0 ms; x"));
}
