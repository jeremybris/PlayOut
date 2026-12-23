//! The overlay's extra tiles and header chips (docs/home-overlay.md, Overlay extras), in the main process:
//!
//! - Frame rate limit: per game, written by the power helper into RivaTuner's own profile of the game's exe
//!   (Profiles\<exe>.cfg [Framerate] Limit, never the Global profile) and remembered in game-extras.json. Limits stay
//!   in the game's profile after it exits (RTSS applies them by itself) and are put on again when it starts.
//! - Sync FPS + refresh: the limit follows the display's refresh rate while on (a global setting that never overwrites
//!   a game's own choice) for games PlayOut started only, never a program the overlay opened over; an explicit pick
//!   turns it off. Every exe a sync limit was written to is remembered in game-extras.json, so turning sync off takes
//!   each one off again, with or without a game running and after a restart.
//! - Performance overlay: PlayOut's own levels, drawn by RTSS from PlayOut's OSD slot, updated once a second while a
//!   PlayOut game runs (also with the overlay closed); the slot is released at Off, when the game ends, on quit, and at
//!   start (a slot a crashed PlayOut left behind), and a release that did not go through is tried again.
//!
//! The frame limit, sync and performance overlay tiles are offered only once an in-game check passed
//! (RTSS_TILES_VERIFIED, or PLAYOUT_RTSS_TILES=1 for that check): until then they are hidden, nothing is limited or
//! drawn, and only clean-up (sync limits taken off, a left-behind OSD slot released) runs.
//! - Auto HDR (auto_hdr.rs), CPU boost (the profile in effect: Custom's own, or a preset's override that the
//!   performance service applies on top of it), and the live fps and watts for the header chips.
//!
//! PORT-NOTE: the TypeScript module is one closure over a few dozen `let`s, run on Node's single thread. Here the
//! state is one mutex-guarded record (never held across an `.await`), every `void promise` is a spawned task, and the
//! two promise chains (`serial`, `emitSoon`) are a [`SerialQueue`] and a flag pair. The order work is queued in is
//! the order of the calls, as in the original.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::api::Unsubscribe;
use playout_shared::overlay::{
    DisplayStatus, OverlayState, PerformanceStatus, PowerChoice, PowerHelperState, PowerProfileId,
    WattsBackendStatusState,
};
use playout_shared::overlay_extras::{
    frame_limit_options, AutoHdrStatus, BoostPresetId, CpuBoostStatus, FrameLimitStatus, LiveStats,
    LiveStatsFpsSource, OverlayExtrasStatus, PerfOverlayLevel, PerfOverlayStatus, RtssStatus,
    RtssStatusState, SyncRefreshStatus, FRAME_LIMIT_MAX, RTSS_OSD_VERIFIED, RTSS_TILES_VERIFIED,
};
use playout_shared::panics::panic_text;
use playout_shared::translate_vars;
use playout_shared::types::{
    PerfSample, PerformanceSettings, PerformanceSettingsPatch, PlayOutEvent, PlayOutEventName,
    Settings, SettingsPatch, SystemStatus,
};
use regex::Regex;

use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::types::{GameProcess, LauncherService, RunningGame};
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, caught, finally};
use crate::native_host::native_ops::HdrState;
use crate::performance::backends::is_helper_outdated_message;
use crate::performance::service::profile_config;
use crate::rtss::memory::is_profile_exe;
use crate::rtss::osd_text::{osd_text, OsdStats};
use crate::rtss::service::GameFps;
use crate::store::settings_store::SettingsStore;
use crate::system::power::{exec_command, CommandRunner};

use super::auto_hdr::AutoHdr;
use super::game_extras_store::{AutoHdrRecord, GameExtras, GameExtrasStore, SerialQueue};
use super::overlay_logic::is_shell_program;

/// How long the game's processes are reused before being listed again, ms.
pub const PIDS_CACHE_MS: i64 = 5_000;
/// The performance overlay's update interval, ms.
pub const OSD_TICK_MS: u64 = 1_000;
/// At game start: how often RTSS's hooked exe is looked for, and for how long before the process name is used.
pub const HOOK_RETRY_MS: u64 = 5_000;
pub const HOOK_WAIT_MS: u64 = 60_000;
/// After that, for the rest of the session: how often a newly hooked exe (the game after its launcher) is looked for.
pub const HOOK_WATCH_MS: u64 = 10_000;
/// A performance overlay release that did not go through is tried again this often, this many times.
pub const OSD_RELEASE_RETRY_MS: u64 = 5_000;
pub const OSD_RELEASE_RETRIES: u32 = 12;
/// The power helper's watts are read again at most this often for the chips and the overlay, ms.
pub const WATTS_REFRESH_MS: i64 = 5_000;
/// Battery, Windows HDR and Auto HDR readings are reused this long, ms.
pub const SLOW_CACHE_MS: i64 = 10_000;
/// Whether Winhanced runs is looked up again after this long, ms.
pub const CLASH_CACHE_MS: i64 = 60_000;
/// Outside sessions, frame limits that could not be taken off (no helper answering yet) are tried again this often,
/// backing off to every LEFTOVER_RETRY_MAX_EVERY ticks while they still cannot.
pub const LEFTOVER_RETRY_MS: u64 = 60_000;
pub const LEFTOVER_RETRY_MAX_EVERY: u32 = 8;

fn tr(key: &str) -> String {
    t_main(key, None)
}

pub fn auto_hdr_note() -> String {
    tr("mainOverlay.extras.autoHdrNote")
}
pub fn clash_text() -> String {
    tr("mainOverlay.extras.winhancedClash")
}
fn hdr_off() -> String {
    tr("mainOverlay.extras.hdrOff")
}
fn start_game() -> String {
    tr("mainOverlay.extras.startGame")
}
fn waiting_for_game() -> String {
    tr("mainOverlay.extras.waiting")
}
pub fn not_verified() -> String {
    tr("mainOverlay.extras.notVerified")
}
pub fn not_on_this_pc() -> String {
    tr("mainOverlay.extras.notOnThisPc")
}
pub fn playout_games_only() -> String {
    tr("mainOverlay.extras.playoutGamesOnly")
}

/// RivaTuner is not installed (not translated in the original either).
const NEEDS_RTSS: &str = "Needs RivaTuner Statistics Server";

// --- the dependency seams --------------------------------------------------------------------------------------------

/// The settings the extras read and change (TS: the inline `settings: { get, update, mutate?, onChange }`).
pub trait OverlayExtrasSettings: Send + Sync {
    fn get(&self) -> Settings;
    fn update(&self, patch: SettingsPatch) -> Settings;
    /// Replace semantics (removing a preset's boost override). `None`: there is no such thing here (TS: `mutate` is
    /// absent) and the mutator was not run; the override is then set to the preset's value.
    fn mutate(&self, mutator: Box<dyn FnOnce(&mut Settings) + Send>) -> Option<Settings> {
        let _ = mutator;
        None
    }
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl OverlayExtrasSettings for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn update(&self, patch: SettingsPatch) -> Settings {
        SettingsStore::update(self, patch)
    }

    fn mutate(&self, mutator: Box<dyn FnOnce(&mut Settings) + Send>) -> Option<Settings> {
        Some(SettingsStore::mutate(self, mutator))
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings| listener(settings))
    }
}

/// The part of the launcher the extras use (TS: the inline `launcher: { running(), gameProcesses?() }`).
#[async_trait]
pub trait OverlayExtrasLauncher: Send + Sync {
    fn running(&self) -> Option<RunningGame>;
    /// The running game's live processes; a launcher without the list answers with none (TS: `gameProcesses?`).
    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        Ok(Vec::new())
    }
}

/// The real launcher: `Arc::new(launcher.clone())` of an `Arc<dyn LauncherService>` is an
/// `Arc<dyn OverlayExtrasLauncher>`.
#[async_trait]
impl<T: LauncherService + ?Sized> OverlayExtrasLauncher for Arc<T> {
    fn running(&self) -> Option<RunningGame> {
        LauncherService::running(&**self)
    }

    async fn game_processes(&self) -> anyhow::Result<Vec<GameProcess>> {
        LauncherService::game_processes(&**self).await
    }
}

/// The part of the performance service the extras use (TS: `Pick<PerformanceService, 'status' | 'rtssHelper' |
/// 'refresh'>`).
// PORT-NOTE: rtss_helper() answers whether the helper's RivaTuner operations are there, not the operations: the
// extras only ever asked whether it was null (the RTSS service does the writing).
#[async_trait]
pub trait OverlayExtrasPerformance: Send + Sync {
    fn status(&self) -> PerformanceStatus;
    /// The power helper is installed, answering and new enough for the RivaTuner operations.
    async fn rtss_helper(&self) -> anyhow::Result<bool>;
    /// Re-reads the watts backend (the helper's current watts) and emits.
    async fn refresh(&self) -> anyhow::Result<PerformanceStatus>;
}

/// The RTSS service as the extras use it (TS: the `RtssService` interface of rtss/service.ts, which the extras' tests
/// fake).
// PORT-NOTE: a trait of this module, so the extras do not depend on how rtss/service.rs shapes its service; the
// wiring implements it for the real one (the methods are the interface's, one to one).
#[async_trait]
pub trait OverlayExtrasRtss: Send + Sync {
    /// missing / stopped / running (+ version). Cached 10 s; `fresh` re-reads.
    async fn status(&self, fresh: bool) -> anyhow::Result<RtssStatus>;
    /// The game's live frame rate from the shared memory; null when none.
    async fn game_fps(&self, pids: &[u32]) -> anyhow::Result<Option<GameFps>>;
    /// The exe RTSS has hooked for these pids (its profile name), or null (not hooked yet).
    async fn hooked_exe(&self, pids: &[u32]) -> anyhow::Result<Option<String>>;
    /// Write <exe>.cfg [Framerate] Limit=fps through the helper (0 puts back what was there), then ask RTSS to reload
    /// profiles. Fails with a user-readable error: no RTSS, no helper, helper error.
    async fn set_frame_limit(&self, exe: &str, fps: i64) -> anyhow::Result<()>;
    /// PlayOut's own exe excluded from hooking, at most once per run unless it failed.
    async fn exclude_self(&self, exe: &str) -> anyhow::Result<()>;
    /// Before the power helper is removed: every limit and hooking exclusion PlayOut wrote is put back.
    async fn restore_all(&self) -> anyhow::Result<i64>;
    /// Write the OSD text into PlayOut's slot (claims one when needed); false when RTSS is absent/busy/full.
    async fn osd_write(&self, text: &str) -> anyhow::Result<bool>;
    /// Clear and release PlayOut's slot. True when no slot of PlayOut's is left; false when it is still held.
    async fn osd_release(&self) -> anyhow::Result<bool>;
    /// Releases the OSD slot.
    async fn dispose(&self) -> anyhow::Result<()>;
}

/// The system readings the extras use (TS: the inline `system: { perf(), status() }`).
#[async_trait]
pub trait OverlayExtrasSystem: Send + Sync {
    async fn perf(&self) -> anyhow::Result<PerfSample>;
    async fn status(&self) -> anyhow::Result<SystemStatus>;
}

/// What a timer runs.
pub type TimerFn = Arc<dyn Fn() + Send + Sync>;
/// Tests: `setInterval(fn, ms)`; answers with the timer's handle.
pub type SetIntervalFn = Arc<dyn Fn(TimerFn, u64) -> u64 + Send + Sync>;
/// Tests: `clearInterval(handle)`.
pub type ClearIntervalFn = Arc<dyn Fn(u64) + Send + Sync>;
/// Tests: the clock, ms.
pub type NowFn = Arc<dyn Fn() -> i64 + Send + Sync>;
/// The display the overlay is on (null: none could be read).
pub type DisplayFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Option<DisplayStatus>>> + Send + Sync>;
/// Windows HDR for a monitor (`\\.\DISPLAYn`); null when unreadable.
pub type HdrStateFn = Arc<dyn Fn(String) -> BoxFuture<'static, Option<HdrState>> + Send + Sync>;

pub struct OverlayExtrasDeps {
    pub settings: Arc<dyn OverlayExtrasSettings>,
    pub events: EventBus,
    pub log: Logger,
    pub launcher: Arc<dyn OverlayExtrasLauncher>,
    /// The overlay's state (TS: `overlay: { state() }`).
    pub overlay: Arc<dyn Fn() -> OverlayState + Send + Sync>,
    pub performance: Arc<dyn OverlayExtrasPerformance>,
    pub rtss: Arc<dyn OverlayExtrasRtss>,
    pub display: DisplayFn,
    pub hdr_state: HdrStateFn,
    pub auto_hdr: Arc<dyn AutoHdr>,
    pub store: Arc<dyn GameExtrasStore>,
    pub system: Arc<dyn OverlayExtrasSystem>,
    /// PlayOut's own exe name for RTSS's "do not hook" profile; null in development (a debug build is not PlayOut).
    pub self_exe: Option<String>,
    /// The frame limit and sync tiles are offered (default: rtss_tiles_offered()).
    pub rtss_tiles: Option<bool>,
    /// The performance overlay tile is offered (default: RTSS_OSD_VERIFIED or rtss_tiles_offered()).
    pub osd_tile: Option<bool>,
    /// Tests: tasklist.exe for the Winhanced check.
    pub run: Option<CommandRunner>,
    pub set_interval: Option<SetIntervalFn>,
    pub clear_interval: Option<ClearIntervalFn>,
    pub now: Option<NowFn>,
}

/// What the frame limit applies to. `via` says how the exe was found.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    /// A PlayOut game id, or 'exe:<lower-case exe>'.
    key: String,
    exe: String,
    game_id: Option<String>,
    via: Via,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    Hooked,
    Stored,
    Process,
}

enum Resolved {
    Target(Target),
    None { reason: String },
}

impl Resolved {
    fn into_parts(self) -> (Option<Target>, Option<String>) {
        match self {
            Resolved::Target(target) => (Some(target), None),
            Resolved::None { reason } => (None, Some(reason)),
        }
    }
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// JS `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// A text that counts in a JS condition (not '').
fn truthy(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.is_empty())
}

/// The RTSS tiles are offered: after the in-game check (RTSS_TILES_VERIFIED), or for that check
/// (PLAYOUT_RTSS_TILES=1). `env`: the environment to read (default: this process's).
pub fn rtss_tiles_offered(env: Option<&HashMap<String, String>>) -> bool {
    let switch = match env {
        Some(env) => env.get("PLAYOUT_RTSS_TILES").cloned(),
        None => std::env::var("PLAYOUT_RTSS_TILES").ok(),
    };
    RTSS_TILES_VERIFIED || switch.as_deref() == Some("1")
}

static TASKLIST_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"([^"]+)""#).expect("static regex"));
static WINHANCED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(winhanced|whservice)").expect("static regex"));

/// Winhanced's processes in `tasklist /FO CSV /NH` output.
pub fn winhanced_running(stdout: &str) -> bool {
    stdout
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .map(|l| {
            TASKLIST_NAME
                .captures(l)
                .and_then(|m| m.get(1))
                .map_or("", |m| m.as_str())
        })
        .any(|name| WINHANCED.is_match(name))
}

/// Settings' CPU boost tile state for the profile in effect.
pub fn cpu_boost_status(p: &PerformanceSettings, active: Option<PowerChoice>) -> CpuBoostStatus {
    let Some(active) = active else {
        return CpuBoostStatus {
            enabled: false,
            available: false,
            reason: Some(tr("mainOverlay.extras.chooseProfile")),
            profile: None,
            overridden: false,
        };
    };
    let Some(profile) = active.profile_id() else {
        // Dynamic TDP keeps boost on (its neutral no-driver part) and moves the watts itself.
        return CpuBoostStatus {
            enabled: true,
            available: false,
            reason: Some(tr("mainOverlay.extras.dynamicTdp")),
            profile: Some(PowerChoice::Dynamic),
            overridden: false,
        };
    };
    let override_ = BoostPresetId::from_profile(profile)
        .and_then(|preset| p.boost_overrides.get(&preset).copied());
    let own = p.profiles.get(&profile).map(|config| config.cpu_boost);
    CpuBoostStatus {
        enabled: profile_config(p, profile).cpu_boost,
        available: true,
        reason: None,
        profile: Some(active),
        overridden: override_.is_some_and(|boost| Some(boost) != own),
    }
}

// --- cached readings -------------------------------------------------------------------------------------------------

type CachedRead<T> = Box<dyn Fn() -> BoxFuture<'static, Result<T, String>> + Send + Sync>;

struct CacheEntry<T: Clone> {
    id: u64,
    at: i64,
    value: Shared<BoxFuture<'static, Result<T, String>>>,
}

/// A value read at most every `ms` (a failed read is not kept). Callers at the same moment share one read.
struct Cached<T: Clone> {
    ms: i64,
    now: NowFn,
    read: CachedRead<T>,
    entry: Mutex<Option<CacheEntry<T>>>,
    next_id: AtomicU64,
}

impl<T: Clone + Send + Sync + 'static> Cached<T> {
    fn new<F>(ms: i64, now: NowFn, read: impl Fn() -> F + Send + Sync + 'static) -> Arc<Self>
    where
        F: Future<Output = Result<T, String>> + Send + 'static,
    {
        Arc::new(Self {
            ms,
            now,
            read: Box::new(move || read().boxed()),
            entry: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    async fn get(&self) -> Result<T, String> {
        let now = (self.now)();
        let (id, value) = {
            let mut entry = self.entry.lock();
            match entry.as_ref() {
                Some(e) if now - e.at < self.ms => (e.id, e.value.clone()),
                _ => {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    // A panic is an error of the read: one that left a shared future would reach only one caller.
                    let read = catch_panic_async((self.read)());
                    let value =
                        async move { read.await.unwrap_or_else(|panic| Err(panic_text(&*panic))) }
                            .boxed()
                            .shared();
                    *entry = Some(CacheEntry {
                        id,
                        at: now,
                        value: value.clone(),
                    });
                    (id, value)
                }
            }
        };
        let result = value.await;
        if result.is_err() {
            let mut entry = self.entry.lock();
            if entry.as_ref().is_some_and(|e| e.id == id) {
                *entry = None;
            }
        }
        result
    }

    fn clear(&self) {
        *self.entry.lock() = None;
    }
}

// --- state -----------------------------------------------------------------------------------------------------------

/// A running interval: one of the injected timers (tests), or a task of this module's own.
enum Timer {
    Injected(u64),
    Task(Option<tokio::task::JoinHandle<()>>),
}

struct Procs {
    at: i64,
    game_id: String,
    list: Vec<GameProcess>,
}

/// What the settings said when they were last looked at (a change from elsewhere is told by the difference).
#[derive(Debug, Clone, PartialEq)]
struct Seen {
    sync: bool,
    level: PerfOverlayLevel,
    boost: String,
}

fn seen_of(s: &Settings) -> Seen {
    Seen {
        sync: s.performance.sync_fps_to_refresh,
        level: s.performance.perf_overlay,
        boost: serde_json::to_string(&(&s.performance.boost_overrides, &s.performance.profiles))
            .unwrap_or_default(),
    }
}

struct State {
    started: bool,
    disposed: bool,
    unsubs: Vec<Unsubscribe>,
    /// The PlayOut game whose session runs (the session events; the launcher may not have caught up when they fire);
    /// null outside sessions. The extras are on only during one: nothing is written and the power helper is not
    /// asked outside it.
    session_game: Option<String>,
    /// The running game's processes, reused for PIDS_CACHE_MS.
    procs: Option<Procs>,
    watts_read_at: i64,
    hook_timer: Option<Timer>,
    /// Bumped by every game start and stop: a step of an earlier game never touches the timer.
    hook_run: u64,
    leftover_timer: Option<Timer>,
    leftover_every: u32,
    leftover_ticks: u32,
    /// The timer stopped because no retry can work (RivaTuner is not installed, or no power helper is: its removal
    /// put the profiles back or kept its record for a later install). The next start, session or performance:status
    /// change tries again; the records stay, nothing else is asked meanwhile.
    leftover_parked: bool,
    osd_timer: Option<Timer>,
    osd_busy: bool,
    osd_shown: bool,
    /// A slot a crashed PlayOut left behind may still be drawn: released at start, and again until a release goes
    /// through.
    release_pending: bool,
    release_timer: Option<Timer>,
    release_tries: u32,
    self_excluded: bool,
    self_busy: bool,
    last_key: String,
    emitting: bool,
    again: bool,
    seen: Seen,
    last_perf: String,
}

/// One game start's wait for RTSS's hook (TS: the locals of `onGameStart`).
struct HookWait {
    game_id: String,
    run_id: u64,
    since: i64,
    progress: Mutex<HookProgress>,
}

#[derive(Default)]
struct HookProgress {
    applied_to: Option<String>,
    busy: bool,
    /// Settled: the hooked exe (or, after HOOK_WAIT_MS, the fallback) has the limit. The session is still watched
    /// (HOOK_WATCH_MS): a game RTSS hooks after its launcher, or after a long login or shader compile, gets it then.
    settled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Stop,
    Wait,
    Settled,
}

struct Inner {
    weak: Weak<Inner>,
    settings: Arc<dyn OverlayExtrasSettings>,
    events: EventBus,
    log: Logger,
    launcher: Arc<dyn OverlayExtrasLauncher>,
    overlay: Arc<dyn Fn() -> OverlayState + Send + Sync>,
    performance: Arc<dyn OverlayExtrasPerformance>,
    rtss: Arc<dyn OverlayExtrasRtss>,
    auto_hdr: Arc<dyn AutoHdr>,
    store: Arc<dyn GameExtrasStore>,
    system: Arc<dyn OverlayExtrasSystem>,
    self_exe: Option<String>,
    rtss_tiles: bool,
    osd_tile: bool,
    set_interval: Option<SetIntervalFn>,
    clear_interval: Option<ClearIntervalFn>,
    now: NowFn,
    /// The runtime the extras were made or started on: where work goes that is started from outside one (an event
    /// emitted from a thread of the host's).
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    state: Mutex<State>,
    /// Every RivaTuner profile write goes through one queue (a pick never races the game-start re-apply).
    queue: SerialQueue,
    display: Arc<Cached<Option<DisplayStatus>>>,
    hdr: Arc<Cached<Option<HdrState>>>,
    auto_hdr_value: Arc<Cached<Option<bool>>>,
    battery: Arc<Cached<Option<f64>>>,
    clash: Arc<Cached<bool>>,
}

/// The overlay's extras (TS: the `OverlayExtras` interface). Cloning gives another handle on the same extras.
#[derive(Clone)]
pub struct OverlayExtras {
    inner: Arc<Inner>,
}

/// The default tasklist.exe runner: `exec_command`.
fn default_run() -> CommandRunner {
    Arc::new(
        |file: &str, args: &[String], timeout_ms| -> BoxFuture<'static, _> {
            let file = file.to_string();
            let args = args.to_vec();
            Box::pin(async move { exec_command(&file, &args, timeout_ms).await })
        },
    )
}

pub fn create_overlay_extras(deps: OverlayExtrasDeps) -> OverlayExtras {
    let OverlayExtrasDeps {
        settings,
        events,
        log,
        launcher,
        overlay,
        performance,
        rtss,
        display,
        hdr_state,
        auto_hdr,
        store,
        system,
        self_exe,
        rtss_tiles,
        osd_tile,
        run,
        set_interval,
        clear_interval,
        now,
    } = deps;
    let now: NowFn = now.unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
    let run = run.unwrap_or_else(default_run);
    let rtss_tiles = rtss_tiles.unwrap_or_else(|| rtss_tiles_offered(None));
    let osd_tile = osd_tile.unwrap_or_else(|| RTSS_OSD_VERIFIED || rtss_tiles_offered(None));

    let display_cache = Cached::new(PIDS_CACHE_MS, now.clone(), move || {
        let read = display();
        async move { Ok(read.await.unwrap_or(None)) }
    });
    let hdr_cache = {
        let display = display_cache.clone();
        Cached::new(SLOW_CACHE_MS, now.clone(), move || {
            let display = display.clone();
            let hdr_state = hdr_state.clone();
            async move {
                Ok(match display.get().await.ok().flatten() {
                    Some(d) => hdr_state(d.name).await,
                    None => None,
                })
            }
        })
    };
    let auto_hdr_value = {
        let auto_hdr = auto_hdr.clone();
        Cached::new(SLOW_CACHE_MS, now.clone(), move || {
            let auto_hdr = auto_hdr.clone();
            async move { auto_hdr.read().await.map_err(|err| err.to_string()) }
        })
    };
    let battery = {
        let system = system.clone();
        Cached::new(SLOW_CACHE_MS, now.clone(), move || {
            let system = system.clone();
            async move {
                let status = system.status().await.ok();
                Ok(status
                    .and_then(|s| s.battery)
                    .filter(|b| b.present)
                    .map(|b| b.percent))
            }
        })
    };
    let clash = Cached::new(CLASH_CACHE_MS, now.clone(), move || {
        let run = run.clone();
        async move {
            let args: Vec<String> = ["/FO", "CSV", "/NH"]
                .iter()
                .map(|a| a.to_string())
                .collect();
            let r = run("tasklist.exe", &args, 10_000).await;
            Ok(r.code == 0 && winhanced_running(&r.stdout))
        }
    });

    let inner = Arc::new_cyclic(|weak| Inner {
        weak: weak.clone(),
        settings,
        events,
        log,
        launcher,
        overlay,
        performance,
        rtss,
        auto_hdr,
        store,
        system,
        self_exe,
        rtss_tiles,
        osd_tile,
        set_interval,
        clear_interval,
        now,
        runtime: Mutex::new(tokio::runtime::Handle::try_current().ok()),
        state: Mutex::new(State {
            started: false,
            disposed: false,
            unsubs: Vec::new(),
            session_game: None,
            procs: None,
            watts_read_at: 0,
            hook_timer: None,
            hook_run: 0,
            leftover_timer: None,
            leftover_every: 1,
            leftover_ticks: 0,
            leftover_parked: false,
            osd_timer: None,
            osd_busy: false,
            osd_shown: false,
            release_pending: true,
            release_timer: None,
            release_tries: 0,
            self_excluded: false,
            self_busy: false,
            last_key: String::new(),
            emitting: false,
            again: false,
            seen: Seen {
                sync: false,
                level: PerfOverlayLevel::Off,
                boost: String::new(),
            },
            last_perf: String::new(),
        }),
        queue: SerialQueue::new(),
        display: display_cache,
        hdr: hdr_cache,
        auto_hdr_value,
        battery,
        clash,
    });
    OverlayExtras { inner }
}

impl Inner {
    fn now(&self) -> i64 {
        (self.now)()
    }

    fn disposed(&self) -> bool {
        self.state.lock().disposed
    }

    fn perf(&self) -> PerformanceSettings {
        self.settings.get().performance
    }

    /// Sync in effect: offered and on.
    fn sync_on(&self) -> bool {
        self.rtss_tiles && self.perf().sync_fps_to_refresh
    }

    fn in_session(&self) -> bool {
        if self.state.lock().session_game.is_some() {
            return true;
        }
        self.launcher.running().is_some()
    }

    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime.lock().clone())
    }

    /// TS `void promise`: the work goes on by itself.
    fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        match self.runtime() {
            Some(handle) => {
                handle.spawn(crate::main_process::log_panic(self.log.clone(), work));
            }
            None => self.log.warn("extras: no async runtime, work dropped"),
        }
    }

    fn set_timer(&self, f: TimerFn, ms: u64) -> Timer {
        if let Some(set_interval) = &self.set_interval {
            return Timer::Injected(set_interval(f, ms));
        }
        let task = self.runtime().map(|handle| {
            handle.spawn(async move {
                let period = Duration::from_millis(ms);
                let mut interval =
                    tokio::time::interval_at(tokio::time::Instant::now() + period, period);
                // setInterval never makes up for ticks it missed.
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    interval.tick().await;
                    f();
                }
            })
        });
        if task.is_none() {
            self.log
                .warn("extras: no async runtime, a timer was not started");
        }
        Timer::Task(task)
    }

    fn clear_timer(&self, timer: Option<Timer>) {
        match timer {
            None => {}
            Some(Timer::Injected(id)) => {
                if let Some(clear_interval) = &self.clear_interval {
                    clear_interval(id);
                }
            }
            Some(Timer::Task(task)) => {
                if let Some(task) = task {
                    task.abort();
                }
            }
        }
    }

    /// Puts a new timer in its slot. Not when the slot was filled (or the extras disposed) meanwhile on another
    /// thread: the new timer is stopped then, never lost while it runs on. Answers whether it was kept.
    fn keep_timer(
        &self,
        slot_of: impl FnOnce(&mut State) -> &mut Option<Timer>,
        timer: Timer,
    ) -> bool {
        let extra = {
            let mut state = self.state.lock();
            let disposed = state.disposed;
            let slot = slot_of(&mut *state);
            if disposed || slot.is_some() {
                Some(timer)
            } else {
                *slot = Some(timer);
                None
            }
        };
        let kept = extra.is_none();
        self.clear_timer(extra);
        kept
    }

    /// The hook wait's timer from now on, in place of the one before; stopped at once when that wait is over (another
    /// game started, or the session ended, meanwhile on another thread).
    fn keep_hook_timer(&self, run_id: u64, timer: Timer) {
        let unused = {
            let mut state = self.state.lock();
            if state.hook_run == run_id {
                state.hook_timer.replace(timer)
            } else {
                Some(timer)
            }
        };
        self.clear_timer(unused);
    }

    /// Every RivaTuner profile write goes through one queue (a pick never races the game-start re-apply). The place
    /// in the queue is taken now, whenever the answer is awaited.
    fn serial<T, F>(&self, work: F) -> impl Future<Output = T> + Send
    where
        F: Future<Output = T> + Send,
        T: Send,
    {
        self.queue.run(work)
    }

    // --- cached readings -------------------------------------------------------------------------------------------

    /// The running game's processes (with the spawned one), reused for PIDS_CACHE_MS.
    async fn game_processes(&self) -> Vec<GameProcess> {
        let Some(running) = self.launcher.running() else {
            return Vec::new();
        };
        let now = self.now();
        {
            let state = self.state.lock();
            if let Some(procs) = &state.procs {
                if procs.game_id == running.game_id && now - procs.at < PIDS_CACHE_MS {
                    return procs.list.clone();
                }
            }
        }
        let mut list: Vec<GameProcess> = self
            .launcher
            .game_processes()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|p| p.pid > 4)
            .collect();
        if let Some(pid) = running.pid.filter(|pid| *pid != 0) {
            if !list.iter().any(|p| p.pid == pid) {
                // No name: the spawned process is not in the list (an empty name is none).
                list.push(GameProcess {
                    pid,
                    name: String::new(),
                });
            }
        }
        let at = self.now();
        self.state.lock().procs = Some(Procs {
            at,
            game_id: running.game_id,
            list: list.clone(),
        });
        list
    }

    async fn game_pids(&self) -> Vec<u32> {
        self.game_processes().await.iter().map(|p| p.pid).collect()
    }

    async fn current_hz(&self) -> Option<i64> {
        let display = self.display.get().await.ok().flatten()?;
        let hz = display.current.hz;
        (hz.is_finite() && hz > 1.0).then(|| js_round(hz) as i64)
    }

    async fn rtss_status(&self, fresh: bool) -> RtssStatus {
        match self.rtss.status(fresh).await {
            Ok(status) => status,
            Err(err) => {
                self.log.debug(format!("extras: RTSS status: {err}"));
                RtssStatus {
                    state: RtssStatusState::Missing,
                    version: None,
                }
            }
        }
    }

    /// Watts for the chips and the overlay: Dynamic TDP's, else the helper's reading; asked again every 5 s.
    fn watts(&self, ps: &PerformanceStatus) -> Option<f64> {
        if ps.watts.state != WattsBackendStatusState::Ready {
            return None;
        }
        let now = self.now();
        let refresh = {
            let mut state = self.state.lock();
            if now - state.watts_read_at >= WATTS_REFRESH_MS {
                state.watts_read_at = now;
                true
            } else {
                false
            }
        };
        if refresh {
            let performance = self.performance.clone();
            self.spawn(async move {
                let _ = performance.refresh().await;
            });
        }
        let w = ps
            .dynamic
            .as_ref()
            .and_then(|d| d.watts)
            .or(ps.watts.current_watts);
        w.filter(|w| w.is_finite()).map(js_round)
    }

    // --- target and availability -----------------------------------------------------------------------------------

    /// The program the frame limit applies to: during a PlayOut game, the exe RTSS hooked for its processes, else the
    /// exe its limit was written to before, else (`fallback`) its spawned process's name. Outside one there is none
    /// (programs PlayOut did not start are never limited).
    async fn resolve_target(&self, fallback: bool, rtss_running: bool) -> Resolved {
        let Some(running) = self.launcher.running() else {
            // Limits are for PlayOut's games, while they run: never another program (the overlay does not open over
            // one).
            return Resolved::None {
                reason: start_game(),
            };
        };
        let key = running.game_id.clone();
        let list = self.game_processes().await;
        let target = |exe: String, via: Via| {
            Resolved::Target(Target {
                key: key.clone(),
                exe,
                game_id: Some(key.clone()),
                via,
            })
        };
        if rtss_running {
            let pids: Vec<u32> = list.iter().map(|p| p.pid).collect();
            let hooked = match self.rtss.hooked_exe(&pids).await {
                Ok(hooked) => hooked,
                Err(err) => {
                    self.log.debug(format!("extras: hooked exe: {err}"));
                    None
                }
            };
            if let Some(hooked) = hooked.filter(|exe| is_profile_exe(exe)) {
                return target(hooked, Via::Hooked);
            }
        }
        let stored = self.store.get(&key).map(|stored| stored.exe);
        if let Some(stored) = stored.filter(|exe| is_profile_exe(exe)) {
            return target(stored, Via::Stored);
        }
        if fallback {
            let own = list
                .iter()
                .find(|p| Some(p.pid) == running.pid)
                .map(|p| p.name.clone())
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    list.iter()
                        .find(|p| !p.name.is_empty())
                        .map(|p| p.name.clone())
                });
            if let Some(own) = own.filter(|exe| is_profile_exe(exe)) {
                return target(own, Via::Process);
            }
        }
        Resolved::None {
            reason: waiting_for_game(),
        }
    }

    /// Why RivaTuner limits cannot be written now (RTSS, then the power helper); undefined when they can.
    async fn write_reason(&self, r: &RtssStatus) -> Option<String> {
        if r.state == RtssStatusState::Missing {
            return Some(NEEDS_RTSS.to_string());
        }
        if r.state == RtssStatusState::Stopped {
            return Some(tr("mainOverlay.extras.rtssStopped"));
        }
        // Outside sessions the power helper is not asked (nothing is written then).
        if !self.in_session() {
            return Some(start_game());
        }
        if self.performance.rtss_helper().await.unwrap_or(false) {
            return None;
        }
        let ps = self.performance.status();
        // No helper method on this PC (or ASUS firmware watts, which never use it): Settings offers nothing to
        // install.
        if ps.watts.state == WattsBackendStatusState::Unsupported
            || ps.watts.method.as_deref() == Some("asus-wmi")
        {
            return Some(not_on_this_pc());
        }
        let outdated = ps.helper == Some(PowerHelperState::Outdated)
            || is_helper_outdated_message(ps.watts.message.as_deref())
            || (ps.watts.state == WattsBackendStatusState::Ready
                && ps.watts.helper_version.is_some());
        Some(if outdated {
            tr("mainOverlay.extras.updateHelper")
        } else {
            tr("mainOverlay.extras.needsHelper")
        })
    }

    // --- frame limit -----------------------------------------------------------------------------------------------

    /// Write a limit (0 puts back what was there) and keep the record of limits on right now ('$on'), which the
    /// session's end (or the next start after a crash) takes off.
    async fn write_limit(&self, key: &str, exe: &str, fps: i64) -> anyhow::Result<()> {
        self.rtss.set_frame_limit(exe, fps).await?;
        let on = self.store.get_on(key);
        if fps != 0 {
            self.store.set_on(key, Some(exe)).await?;
        } else if on.is_some_and(|on| lower(&on) == lower(exe)) {
            self.store.set_on(key, None).await?;
        }
        Ok(())
    }

    /// The exes other than the target's that a limit of its key was (or may still be) written to, once each.
    fn other_exes(&self, t: &Target, stored: Option<&GameExtras>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for exe in [
            stored.map(|s| s.exe.clone()),
            self.store.get_synced(&t.key),
            self.store.get_on(&t.key),
        ]
        .into_iter()
        .flatten()
        {
            if !exe.is_empty()
                && lower(&exe) != lower(&t.exe)
                && !out.iter().any(|o| lower(o) == lower(&exe))
            {
                out.push(exe);
            }
        }
        out
    }

    /// Put the limit in effect for a target: the display's rate with sync on, else the game's own choice (0 puts back
    /// what was there before PlayOut, which also takes off an earlier sync limit). A limit written to another exe for
    /// the same game before is taken off it, and the game's record moves to the new exe.
    async fn apply_for(&self, t: &Target) -> anyhow::Result<()> {
        let stored = self.store.get(&t.key);
        let hz = if self.sync_on() {
            self.current_hz().await
        } else {
            None
        };
        let fps = hz.or(stored.as_ref().map(|s| s.frame_limit)).unwrap_or(0);
        for old in self.other_exes(t, stored.as_ref()) {
            if let Err(err) = self.write_limit(&t.key, &old, 0).await {
                self.log
                    .warn(format!("extras: taking the limit off {old}: {err}"));
            }
        }
        if let Some(stored) = &stored {
            if lower(&stored.exe) != lower(&t.exe) {
                let moved = (stored.frame_limit != 0).then(|| GameExtras {
                    frame_limit: stored.frame_limit,
                    exe: t.exe.clone(),
                });
                self.store.set(&t.key, moved).await?;
            }
        }
        self.write_limit(&t.key, &t.exe, fps).await?;
        self.store
            .set_synced(&t.key, hz.map(|_| t.exe.as_str()))
            .await?;
        self.log.info(format!(
            "extras: frame limit {} for {}{}",
            if fps != 0 {
                fps.to_string()
            } else {
                "off".to_string()
            },
            t.exe,
            if hz.is_some() {
                " (follows the display)"
            } else {
                ""
            }
        ));
        Ok(())
    }

    /// Take every sync limit off (sync is off): 0 puts back what was there (another game's own choice goes on again
    /// only in its own session). `skip` is the key apply_for handles.
    async fn unsync_all(&self, skip: Option<&str>) {
        for (key, exe) in self.store.all_synced() {
            if Some(key.as_str()) == skip {
                continue;
            }
            let taken: anyhow::Result<()> = async {
                self.write_limit(&key, &exe, 0).await?;
                self.store.set_synced(&key, None).await?;
                Ok(())
            }
            .await;
            match taken {
                Ok(()) => self.log.info(format!("extras: sync limit taken off {exe}")),
                Err(err) => self
                    .log
                    .warn(format!("extras: taking the sync limit off {exe}: {err}")),
            }
        }
    }

    /// Re-apply when limits can be written (sync changes, display changes): sync off takes every sync limit off; then
    /// the running PlayOut game gets the limit in effect. A program the overlay opened over is never touched here.
    async fn apply_current(&self, why: &str) {
        let r = self.rtss_status(false).await;
        if self.write_reason(&r).await.is_some() {
            return;
        }
        let t = if self.rtss_tiles && self.launcher.running().is_some() {
            self.resolve_target(true, true).await.into_parts().0
        } else {
            None
        };
        if !self.sync_on() {
            self.unsync_all(t.as_ref().map(|t| t.key.as_str())).await;
        }
        let Some(t) = t else { return };
        if let Err(err) = self.apply_for(&t).await {
            self.log.warn(format!("extras: frame limit ({why}): {err}"));
        }
    }

    /// At a session's start and when the helper becomes ready in one: sync limits left on while sync is off go.
    async fn clean_up_synced(&self) {
        if self.disposed()
            || !self.in_session()
            || self.sync_on()
            || self.store.all_synced().is_empty()
        {
            return;
        }
        let r = self.rtss_status(false).await;
        if self.write_reason(&r).await.is_some() {
            return;
        }
        self.unsync_all(None).await;
    }

    fn stop_hook_wait(&self) {
        let timer = {
            let mut state = self.state.lock();
            state.hook_run += 1;
            state.hook_timer.take()
        };
        self.clear_timer(timer);
    }

    fn hook_timer_fn(&self, wait: &Arc<HookWait>) -> TimerFn {
        let weak = self.weak.clone();
        let wait = wait.clone();
        Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                inner.hook_step(&wait);
            }
        })
    }

    /// At game start: put the limit (sync or the game's own choice) on as soon as the game's exe is known. RTSS hooks
    /// a game some seconds after it starts; until then the exe its limit was written to before is used, and after
    /// HOOK_WAIT_MS without a hook the spawned process's name.
    fn on_game_start(&self, game_id: &str) {
        self.stop_hook_wait();
        self.state.lock().procs = None;
        if !self.rtss_tiles {
            return;
        }
        let run_id = self.state.lock().hook_run;
        let wait = Arc::new(HookWait {
            game_id: game_id.to_string(),
            run_id,
            since: self.now(),
            progress: Mutex::new(HookProgress::default()),
        });
        let timer = self.set_timer(self.hook_timer_fn(&wait), HOOK_RETRY_MS);
        self.keep_hook_timer(run_id, timer);
        self.hook_step(&wait);
    }

    async fn hook_attempt(&self, wait: &HookWait) -> anyhow::Result<Step> {
        let running = self.launcher.running();
        if self.disposed() || running.map(|r| r.game_id).as_deref() != Some(wait.game_id.as_str()) {
            return Ok(Step::Stop);
        }
        let r = self.rtss_status(false).await;
        let settled = wait.progress.lock().settled;
        let final_ = settled || self.now() - wait.since >= HOOK_WAIT_MS as i64;
        let or_wait = if final_ { Step::Settled } else { Step::Wait };
        if r.state == RtssStatusState::Missing {
            return Ok(Step::Stop);
        }
        // RTSS may be started after the game (it is often started on demand): keep looking.
        if r.state != RtssStatusState::Running {
            return Ok(or_wait);
        }
        if self.write_reason(&r).await.is_some() {
            return Ok(Step::Stop);
        }
        let Some(t) = self.resolve_target(final_, true).await.into_parts().0 else {
            return Ok(or_wait);
        };
        // Once settled, only an exe RTSS hooked moves the limit (never back to a fallback).
        if settled && t.via != Via::Hooked {
            return Ok(Step::Settled);
        }
        let applied = wait
            .progress
            .lock()
            .applied_to
            .as_ref()
            .is_some_and(|applied| lower(applied) == lower(&t.exe));
        if !applied {
            self.serial(self.apply_for(&t)).await?;
            wait.progress.lock().applied_to = Some(t.exe.clone());
            self.emit_soon();
        }
        Ok(if t.via == Via::Hooked || final_ {
            Step::Settled
        } else {
            Step::Wait
        })
    }

    fn hook_step(&self, wait: &Arc<HookWait>) {
        {
            let mut progress = wait.progress.lock();
            if progress.busy {
                return;
            }
            progress.busy = true;
        }
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        let wait = wait.clone();
        self.spawn(async move {
            let next = match caught(inner.hook_attempt(&wait)).await {
                Ok(next) => next,
                Err(err) => {
                    inner
                        .log
                        .warn(format!("extras: frame limit at game start: {err}"));
                    Step::Stop
                }
            };
            wait.progress.lock().busy = false;
            if wait.run_id != inner.state.lock().hook_run {
                return;
            }
            match next {
                Step::Stop => {
                    // As stop_hook_wait(), but only while this is still the wait that runs.
                    let timer = {
                        let mut state = inner.state.lock();
                        if state.hook_run == wait.run_id {
                            state.hook_run += 1;
                            state.hook_timer.take()
                        } else {
                            None
                        }
                    };
                    inner.clear_timer(timer);
                }
                Step::Settled => {
                    let first = {
                        let mut progress = wait.progress.lock();
                        !std::mem::replace(&mut progress.settled, true)
                    };
                    if first {
                        let timer = inner.set_timer(inner.hook_timer_fn(&wait), HOOK_WATCH_MS);
                        inner.keep_hook_timer(wait.run_id, timer);
                    }
                }
                Step::Wait => {}
            }
        });
    }

    /// At a session's end, and at start with no session (a crash left them): every limit PlayOut wrote is taken off
    /// (0 puts back what the profile held before PlayOut), so a game started outside PlayOut runs without them. The
    /// games' own choices stay remembered and go on again at their next session. Nothing to take off: the helper is
    /// not asked. `skip`: the key of the game whose session starts (its own start puts its limit right).
    async fn take_off_all(&self, why: &str, skip: Option<&str>) {
        if self.disposed() {
            return;
        }
        let mut on: IndexMap<String, Vec<(String, String)>> = IndexMap::new();
        for (key, exe) in self
            .store
            .all_on()
            .into_iter()
            .chain(self.store.all_synced())
        {
            if Some(key.as_str()) == skip {
                continue;
            }
            on.entry(lower(&exe)).or_default().push((key, exe));
        }
        for list in on.values() {
            let Some((_, exe)) = list.first() else {
                continue;
            };
            let taken: anyhow::Result<()> = async {
                self.rtss.set_frame_limit(exe, 0).await?;
                for (key, e) in list {
                    if self.store.get_on(key).as_ref() == Some(e) {
                        self.store.set_on(key, None).await?;
                    }
                    if self.store.get_synced(key).as_ref() == Some(e) {
                        self.store.set_synced(key, None).await?;
                    }
                }
                Ok(())
            }
            .await;
            match taken {
                Ok(()) => self
                    .log
                    .info(format!("extras: frame limit taken off {exe} ({why})")),
                Err(err) => self
                    .log
                    .warn(format!("extras: taking the limit off {exe} ({why}): {err}")),
            }
        }
    }

    /// Limits PlayOut wrote are (or may still be) on: what take_off_all takes off.
    fn leftovers(&self) -> bool {
        !self.store.all_on().is_empty() || !self.store.all_synced().is_empty()
    }

    /// A retry outside sessions cannot work now: RivaTuner or the power helper is not installed (not just not
    /// answering).
    async fn leftover_hopeless(&self) -> bool {
        if self.rtss_status(false).await.state == RtssStatusState::Missing {
            return true;
        }
        let ps = self.performance.status();
        ps.watts.state == WattsBackendStatusState::NotInstalled
            || ps.watts.state == WattsBackendStatusState::Unsupported
            || ps.watts.method.as_deref() == Some("asus-wmi")
    }

    /// Outside sessions, limits that could not be taken off (the helper was not answering at start-up or at the
    /// session's end) are tried again on a backing-off timer until they are gone, so a game started outside PlayOut
    /// does not keep them. Nothing is left on: no timer, and nothing is asked.
    fn sync_leftover_retry(&self) {
        let (off, parked, running) = {
            let state = self.state.lock();
            (
                state.disposed || !state.started,
                state.leftover_parked,
                state.leftover_timer.is_some(),
            )
        };
        if off || self.in_session() || !self.leftovers() || parked {
            let timer = {
                let mut state = self.state.lock();
                state.leftover_every = 1;
                state.leftover_ticks = 0;
                state.leftover_timer.take()
            };
            self.clear_timer(timer);
            return;
        }
        if running {
            return;
        }
        let weak = self.weak.clone();
        let timer = self.set_timer(
            Arc::new(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.leftover_tick();
                }
            }),
            LEFTOVER_RETRY_MS,
        );
        self.keep_timer(|state| &mut state.leftover_timer, timer);
    }

    /// One tick of the leftover timer: a try, at the pace the back-off is at.
    fn leftover_tick(&self) {
        {
            let mut state = self.state.lock();
            state.leftover_ticks += 1;
            if state.leftover_ticks % state.leftover_every != 0 {
                return;
            }
            state.leftover_ticks = 0;
        }
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        let work = {
            let inner = inner.clone();
            self.serial(async move {
                if inner.leftover_hopeless().await {
                    inner.state.lock().leftover_parked = true;
                } else {
                    inner.take_off_outside().await;
                }
            })
        };
        self.spawn(async move {
            // `.catch(() => undefined).finally(...)`.
            let _ = catch_panic_async(work).await;
            if inner.leftovers() {
                let mut state = inner.state.lock();
                state.leftover_every = (state.leftover_every * 2).min(LEFTOVER_RETRY_MAX_EVERY);
            }
            inner.sync_leftover_retry();
        });
    }

    /// Outside sessions: what is left on comes off (a session that started meanwhile puts its own right).
    async fn take_off_outside(&self) {
        if self.in_session() || !self.leftovers() {
            return;
        }
        self.take_off_all("left on", None).await;
    }

    // --- Auto HDR --------------------------------------------------------------------------------------------------

    /// The overlay's Auto HDR choice is on only during sessions: Windows' own value is kept ('$autoHdr' before) when
    /// PlayOut first changes it, and put back at the session's end (or at the next start after a crash).
    async fn auto_hdr_on(&self) -> anyhow::Result<()> {
        let rec = self.store.auto_hdr();
        let Some(want) = rec.want else {
            return Ok(());
        };
        if self.disposed() || !self.in_session() {
            return Ok(());
        }
        let current = self.auto_hdr.read().await?;
        if current == Some(want) {
            return Ok(());
        }
        if rec.before.is_none() {
            self.store
                .set_auto_hdr(AutoHdrRecord {
                    want: Some(want),
                    before: Some(current),
                })
                .await?;
        }
        self.auto_hdr.write(want).await?;
        self.auto_hdr_value.clear();
        self.log.info(format!(
            "extras: Auto HDR {} for the session",
            if want { "on" } else { "off" }
        ));
        Ok(())
    }

    async fn auto_hdr_back(&self, why: &str) -> anyhow::Result<()> {
        let rec = self.store.auto_hdr();
        let Some(before) = rec.before else {
            return Ok(());
        };
        // Not set before PlayOut: Windows' default, off.
        self.auto_hdr.write(before.unwrap_or(false)).await?;
        self.store
            .set_auto_hdr(AutoHdrRecord {
                want: rec.want,
                before: None,
            })
            .await?;
        self.auto_hdr_value.clear();
        self.log.info(format!("extras: Auto HDR put back ({why})"));
        Ok(())
    }
}

impl Inner {
    // --- performance overlay ---------------------------------------------------------------------------------------

    fn stop_release_retry(&self) {
        let timer = {
            let mut state = self.state.lock();
            state.release_tries = 0;
            state.release_timer.take()
        };
        self.clear_timer(timer);
    }

    async fn osd_stats(&self) -> OsdStats {
        let ps = self.performance.status();
        let pids = self.game_pids().await;
        let game = self.rtss.game_fps(&pids).await.ok().flatten();
        let dynamic = ps.dynamic.as_ref();
        let fps = game.as_ref().map(|g| g.fps).or(dynamic.and_then(|d| d.fps));
        let measured = match &game {
            Some(game) => game.frame_time_ms,
            None => dynamic.and_then(|d| d.frame_time_ms),
        };
        // `fps ? 1000 / fps : null`: not for 0 (or NaN).
        let frame_time_ms = measured.or(fps
            .filter(|fps| *fps != 0.0 && !fps.is_nan())
            .map(|fps| 1000.0 / fps));
        let sample = self.system.perf().await.ok();
        let ram = sample.as_ref().and_then(|s| {
            let used = s.memory_used_mb?;
            let total = s.memory_total_mb.filter(|t| *t != 0.0 && !t.is_nan())?;
            Some(100.0 * used / total)
        });
        OsdStats {
            fps,
            frame_time_ms,
            cpu_percent: sample.as_ref().and_then(|s| s.cpu_percent),
            gpu_percent: sample.as_ref().and_then(|s| s.gpu_percent),
            watts: self.watts(&ps),
            ram_percent: ram,
            battery_percent: self.battery.get().await.ok().flatten(),
        }
    }

    async fn osd_tick(&self) {
        let level = self.perf().perf_overlay;
        let running = self.launcher.running().is_some();
        {
            let mut state = self.state.lock();
            if state.osd_busy || state.disposed || level == PerfOverlayLevel::Off || !running {
                return;
            }
            state.osd_busy = true;
        }
        finally(self.osd_draw(level), || {
            self.state.lock().osd_busy = false;
        })
        .await;
    }

    /// One update of the performance overlay (the body of osd_tick's `try`).
    async fn osd_draw(&self, level: PerfOverlayLevel) {
        let stats = self.osd_stats().await;
        let now =
            chrono::DateTime::<chrono::Utc>::from_timestamp_millis(self.now()).unwrap_or_default();
        let text = osd_text(level, &stats, now, self.settings.get().ui.clock24h);
        if self.perf().perf_overlay == PerfOverlayLevel::Off {
            return;
        }
        {
            let state = self.state.lock();
            if state.disposed || state.osd_timer.is_none() {
                return;
            }
        }
        let ok = match self.rtss.osd_write(&text).await {
            Ok(ok) => ok,
            Err(err) => {
                self.log.debug(format!("extras: OSD write: {err}"));
                false
            }
        };
        let changed = {
            let mut state = self.state.lock();
            if ok != state.osd_shown {
                state.osd_shown = ok;
                true
            } else {
                false
            }
        };
        if changed {
            self.emit_soon();
        }
    }

    /// `void syncOsd()`.
    fn spawn_sync_osd(&self) {
        if let Some(inner) = self.weak.upgrade() {
            self.spawn(async move { inner.sync_osd().await });
        }
    }

    /// Draw while a PlayOut game runs and the level is not 0; release the slot otherwise.
    async fn sync_osd(&self) {
        let want = !self.disposed()
            && self.osd_tile
            && self.perf().perf_overlay > PerfOverlayLevel::Off
            && self.launcher.running().is_some();
        if want {
            self.stop_release_retry();
            let start = {
                let mut state = self.state.lock();
                state.release_pending = true;
                state.osd_timer.is_none()
            };
            if start {
                let weak = self.weak.clone();
                let timer = self.set_timer(
                    Arc::new(move || {
                        if let Some(inner) = weak.upgrade() {
                            let work = inner.clone();
                            inner.spawn(async move { work.osd_tick().await });
                        }
                    }),
                    OSD_TICK_MS,
                );
                if self.keep_timer(|state| &mut state.osd_timer, timer) {
                    self.osd_tick().await;
                }
            }
            return;
        }
        let (timer, was) = {
            let mut state = self.state.lock();
            if state.osd_timer.is_none() && !state.osd_shown && !state.release_pending {
                return;
            }
            let was = state.osd_shown;
            state.osd_shown = false;
            (state.osd_timer.take(), was)
        };
        self.clear_timer(timer);
        let released = match self.rtss.osd_release().await {
            Ok(released) => released,
            Err(err) => {
                self.log.warn(format!("extras: releasing the OSD: {err}"));
                false
            }
        };
        let (stop, retry) = {
            let mut state = self.state.lock();
            state.release_pending = !released;
            let stop = !state.release_pending || state.disposed;
            (stop, !stop && state.release_timer.is_none())
        };
        if stop {
            self.stop_release_retry();
        } else if retry {
            let weak = self.weak.clone();
            let timer = self.set_timer(
                Arc::new(move || {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let give_up = {
                        let mut state = inner.state.lock();
                        state.release_tries += 1;
                        state.release_tries >= OSD_RELEASE_RETRIES
                    };
                    if give_up {
                        inner.stop_release_retry();
                    }
                    inner.spawn_sync_osd();
                }),
                OSD_RELEASE_RETRY_MS,
            );
            self.keep_timer(|state| &mut state.release_timer, timer);
        }
        if was {
            self.emit_soon();
        }
    }

    // --- self exclusion --------------------------------------------------------------------------------------------

    async fn exclude_self(&self) {
        let Some(exe) = self.self_exe.as_deref().filter(|exe| !exe.is_empty()) else {
            return;
        };
        {
            let mut state = self.state.lock();
            if state.self_excluded || state.self_busy || state.disposed {
                return;
            }
            state.self_busy = true;
        }
        let excluded: anyhow::Result<bool> = caught(async {
            let r = self.rtss_status(false).await;
            if r.state == RtssStatusState::Missing {
                return Ok(false);
            }
            if !self.performance.rtss_helper().await.unwrap_or(false) {
                return Ok(false);
            }
            self.rtss.exclude_self(exe).await?;
            Ok(true)
        })
        .await;
        if let Err(err) = &excluded {
            self.log
                .warn(format!("extras: excluding {exe} from RivaTuner: {err}"));
        }
        let mut state = self.state.lock();
        if matches!(excluded, Ok(true)) {
            state.self_excluded = true;
        }
        state.self_busy = false;
    }

    // --- status ----------------------------------------------------------------------------------------------------

    async fn status(&self) -> OverlayExtrasStatus {
        let p = self.perf();
        let r = self.rtss_status(false).await;
        let running = r.state == RtssStatusState::Running;
        let (why, resolved, hz) = tokio::join!(
            self.write_reason(&r),
            self.resolve_target(true, running),
            self.current_hz()
        );
        let why = truthy(why);
        let (t, resolved_reason) = resolved.into_parts();
        let stored = t.as_ref().and_then(|t| self.store.get(&t.key));
        let chosen = stored.map_or(0, |s| s.frame_limit);
        let reason = if !self.rtss_tiles {
            truthy(Some(not_verified()))
        } else {
            why.clone().or(truthy(resolved_reason))
        };
        let synced = hz.filter(|_| self.sync_on());
        let frame_limit = FrameLimitStatus {
            available: reason.is_none(),
            reason,
            fps: synced.unwrap_or(chosen),
            chosen,
            options: frame_limit_options(hz.map(|hz| hz as f64)),
            exe: t.as_ref().map(|t| t.exe.clone()),
            game_id: t.as_ref().and_then(|t| truthy(t.game_id.clone())),
        };
        // Sync is a global setting: it can be turned on before a game runs (it applies when one starts).
        let sync_reason = if !self.rtss_tiles {
            truthy(Some(not_verified()))
        } else {
            why
        };
        let sync = SyncRefreshStatus {
            enabled: self.rtss_tiles && p.sync_fps_to_refresh,
            available: sync_reason.is_none(),
            reason: sync_reason,
            hz,
        };
        // Drawn only while a PlayOut game runs: over a game started elsewhere, the tile says so instead of doing
        // nothing.
        let program = (self.overlay)().program.unwrap_or_default();
        let other_game = self.launcher.running().is_none()
            && !program.is_empty()
            && is_profile_exe(&program)
            && !is_shell_program(&program);
        let overlay_reason = truthy(if !self.osd_tile {
            Some(not_verified())
        } else if r.state == RtssStatusState::Missing {
            Some(NEEDS_RTSS.to_string())
        } else if r.state == RtssStatusState::Stopped {
            Some(tr("mainOverlay.extras.rtssStopped"))
        } else if other_game {
            Some(playout_games_only())
        } else {
            None
        });
        let perf_overlay = PerfOverlayStatus {
            level: p.perf_overlay,
            available: overlay_reason.is_none(),
            reason: overlay_reason,
            drawing: self.state.lock().osd_shown,
        };
        let (auto_hdr, clashing) = tokio::join!(self.auto_hdr_status(), async {
            if r.state == RtssStatusState::Missing {
                false
            } else {
                self.clash.get().await.unwrap_or(false)
            }
        });
        OverlayExtrasStatus {
            rtss: r.clone(),
            rtss_tiles: self.rtss_tiles,
            osd_tile: self.osd_tile,
            frame_limit,
            sync,
            perf_overlay,
            auto_hdr,
            cpu_boost: cpu_boost_status(&p, self.performance.status().active),
            clash: clashing.then(clash_text),
        }
    }

    async fn auto_hdr_status(&self) -> AutoHdrStatus {
        let state = self.hdr.get().await.ok().flatten();
        let hdr_on = state.map(|s| s.enabled);
        let (enabled, read_failed) = match self.auto_hdr_value.get().await {
            Ok(enabled) => (enabled, false),
            Err(err) => {
                self.log.debug(format!("extras: Auto HDR: {err}"));
                (None, true)
            }
        };
        let reason = truthy(if hdr_on == Some(false) {
            Some(hdr_off())
        } else if read_failed {
            Some(tr("mainOverlay.extras.autoHdrUnreadable"))
        } else {
            None
        });
        AutoHdrStatus {
            enabled,
            hdr_on,
            available: reason.is_none(),
            reason,
            note: auto_hdr_note(),
        }
    }

    /// Recompute the status and emit 'overlay:extras' when it differs from the last one sent.
    fn emit_soon(&self) {
        {
            let mut state = self.state.lock();
            if state.disposed || !state.started {
                return;
            }
            if state.emitting {
                state.again = true;
                return;
            }
            state.emitting = true;
        }
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        self.spawn(async move {
            match catch_panic_async(inner.status()).await {
                Ok(status) => {
                    let key = serde_json::to_string(&status).unwrap_or_default();
                    let emit = {
                        let mut state = inner.state.lock();
                        if key != state.last_key && !state.disposed {
                            state.last_key = key;
                            true
                        } else {
                            false
                        }
                    };
                    if emit {
                        inner.events.emit(PlayOutEvent::OverlayExtras(status));
                    }
                }
                Err(panic) => inner
                    .log
                    .debug(format!("extras: status: {}", panic_text(&*panic))),
            }
            let again = {
                let mut state = inner.state.lock();
                state.emitting = false;
                std::mem::take(&mut state.again)
            };
            if again {
                inner.emit_soon();
            }
        });
    }

    /// After a change: the status, emitted at once.
    async fn changed(&self) -> OverlayExtrasStatus {
        let status = self.status().await;
        self.state.lock().last_key = serde_json::to_string(&status).unwrap_or_default();
        self.events
            .emit(PlayOutEvent::OverlayExtras(status.clone()));
        status
    }

    /// Change a setting of the extras' own: what the settings will say is noted first, so the change is not taken
    /// for one from elsewhere (its change is not re-applied).
    fn update_seen(&self, note: impl FnOnce(&mut Seen), patch: PerformanceSettingsPatch) {
        note(&mut self.state.lock().seen);
        self.settings.update(SettingsPatch {
            performance: Some(patch),
            ..SettingsPatch::default()
        });
        let seen = seen_of(&self.settings.get());
        self.state.lock().seen = seen;
    }

    // --- settings changes from elsewhere ---------------------------------------------------------------------------

    fn on_settings(&self, s: &Settings) {
        let next = seen_of(s);
        let prev = std::mem::replace(&mut self.state.lock().seen, next.clone());
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        // Outside sessions only the setting changes: it applies at the next game's start.
        if prev.sync != next.sync && self.rtss_tiles && self.in_session() {
            let work = self.serial(async move { inner.apply_current("sync").await });
            self.spawn(work);
        }
        if prev.level != next.level {
            self.spawn_sync_osd();
        }
        if prev != next {
            self.emit_soon();
        }
    }

    fn on_performance(&self, ps: &PerformanceStatus) {
        let key = serde_json::to_string(&(
            &ps.active,
            &ps.helper,
            &ps.watts.state,
            &ps.watts.helper_version,
            &ps.watts.message,
        ))
        .unwrap_or_default();
        {
            let mut state = self.state.lock();
            if key == state.last_perf {
                return;
            }
            state.last_perf = key;
            state.leftover_parked = false;
        }
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        if self.in_session() {
            {
                let inner = inner.clone();
                self.spawn(async move { inner.exclude_self().await });
            }
            // The helper may be back: what other games left on comes off.
            let session_game = self.state.lock().session_game.clone();
            let current = session_game.or_else(|| self.launcher.running().map(|r| r.game_id));
            let take_off = {
                let inner = inner.clone();
                self.serial(async move { inner.take_off_all("left on", current.as_deref()).await })
            };
            self.spawn(take_off);
            let clean_up = self.serial(async move { inner.clean_up_synced().await });
            self.spawn(clean_up);
        } else if self.leftovers() {
            // Outside sessions only limits still left on are taken off (the helper may answer now); nothing else.
            let take_off = {
                let inner = inner.clone();
                self.serial(async move { inner.take_off_outside().await })
            };
            self.spawn(async move {
                let _ = catch_panic_async(take_off).await;
                inner.sync_leftover_retry();
            });
        }
        self.emit_soon();
    }

    fn session_started(&self, game_id: &str) {
        {
            let mut state = self.state.lock();
            state.session_game = Some(game_id.to_string());
            state.leftover_parked = false;
        }
        self.sync_leftover_retry();
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        {
            let inner = inner.clone();
            self.spawn(async move { inner.exclude_self().await });
        }
        // Limits of other games still on (their end could not take them off: no helper then) come off now.
        let take_off = {
            let inner = inner.clone();
            let game_id = game_id.to_string();
            self.serial(async move { inner.take_off_all("left on", Some(&game_id)).await })
        };
        self.spawn(take_off);
        let clean_up = {
            let inner = inner.clone();
            self.serial(async move { inner.clean_up_synced().await })
        };
        self.spawn(clean_up);
        let hdr_on = self.serial(async move {
            if let Err(err) = inner.auto_hdr_on().await {
                inner.log.warn(format!("extras: Auto HDR: {err}"));
            }
        });
        self.spawn(hdr_on);
        self.on_game_start(game_id);
        self.spawn_sync_osd();
        self.emit_soon();
    }

    /// No session (any more): the limits and Auto HDR of the session (or of the last run) come off.
    fn take_off_and_put_back(&self, why: &'static str) {
        let Some(inner) = self.weak.upgrade() else {
            return;
        };
        let take_off = {
            let inner = inner.clone();
            self.serial(async move { inner.take_off_all(why, None).await })
        };
        {
            let inner = inner.clone();
            self.spawn(async move {
                let _ = catch_panic_async(take_off).await;
                inner.sync_leftover_retry();
            });
        }
        let hdr_back = self.serial(async move {
            if let Err(err) = inner.auto_hdr_back(why).await {
                inner
                    .log
                    .warn(format!("extras: putting Auto HDR back: {err}"));
            }
        });
        self.spawn(hdr_back);
        self.spawn_sync_osd();
        self.emit_soon();
    }

    fn session_ended(&self, game_id: &str) {
        {
            let mut state = self.state.lock();
            if state.session_game.as_deref() != Some(game_id) {
                return;
            }
            state.session_game = None;
        }
        self.stop_hook_wait();
        self.state.lock().procs = None;
        // The session's limits and Auto HDR come off: a game started outside PlayOut runs without them. Each game's
        // own choice stays remembered and goes on again at its next session.
        self.take_off_and_put_back("the game ended");
    }
}

impl OverlayExtras {
    pub fn start(&self) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            if state.started || state.disposed {
                return;
            }
            state.started = true;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            *inner.runtime.lock() = Some(handle);
        }
        let seen = seen_of(&inner.settings.get());
        inner.state.lock().seen = seen;
        let on_settings = {
            let weak = inner.weak.clone();
            inner.settings.on_change(Arc::new(move |s: &Settings| {
                if let Some(inner) = weak.upgrade() {
                    inner.on_settings(s);
                }
            }))
        };
        let on_performance = {
            let weak = inner.weak.clone();
            inner
                .events
                .on(PlayOutEventName::PerformanceStatus, move |event| {
                    if let (Some(inner), PlayOutEvent::PerformanceStatus(ps)) =
                        (weak.upgrade(), event)
                    {
                        inner.on_performance(ps);
                    }
                })
        };
        let on_overlay = {
            let weak = inner.weak.clone();
            inner.events.on(PlayOutEventName::OverlayState, move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.emit_soon();
                }
            })
        };
        let on_session_started = {
            let weak = inner.weak.clone();
            inner
                .events
                .on(PlayOutEventName::SessionStarted, move |event| {
                    if let (Some(inner), PlayOutEvent::SessionStarted(e)) = (weak.upgrade(), event)
                    {
                        inner.session_started(&e.game_id);
                    }
                })
        };
        let on_session_ended = {
            let weak = inner.weak.clone();
            inner
                .events
                .on(PlayOutEventName::SessionEnded, move |event| {
                    if let (Some(inner), PlayOutEvent::SessionEnded(e)) = (weak.upgrade(), event) {
                        inner.session_ended(&e.game_id);
                    }
                })
        };
        inner.state.lock().unsubs = vec![
            on_settings,
            on_performance,
            on_overlay,
            on_session_started,
            on_session_ended,
        ];
        match inner.launcher.running() {
            Some(running) => inner.session_started(&running.game_id),
            // No session: what a crash (or an older PlayOut, which left limits on by design) left on comes off.
            None => inner.take_off_and_put_back("left on by the last run"),
        }
    }

    pub async fn status(&self) -> OverlayExtrasStatus {
        self.inner.status().await
    }

    pub async fn live_stats(&self) -> LiveStats {
        let inner = &self.inner;
        let ps = inner.performance.status();
        let r = inner.rtss_status(false).await;
        let game = if r.state == RtssStatusState::Running {
            let pids = inner.game_pids().await;
            inner.rtss.game_fps(&pids).await.ok().flatten()
        } else {
            None
        };
        let w = inner.watts(&ps);
        if let Some(game) = game.filter(|g| g.fps.is_finite()) {
            return LiveStats {
                fps: Some(js_round(game.fps)),
                frame_time_ms: game.frame_time_ms,
                fps_source: Some(LiveStatsFpsSource::Rtss),
                watts: w,
            };
        }
        let dynamic = ps.dynamic.as_ref();
        if let Some(fps) = dynamic.and_then(|d| d.fps).filter(|fps| fps.is_finite()) {
            return LiveStats {
                fps: Some(js_round(fps)),
                frame_time_ms: dynamic.and_then(|d| d.frame_time_ms),
                fps_source: Some(LiveStatsFpsSource::Presentmon),
                watts: w,
            };
        }
        LiveStats {
            fps: None,
            frame_time_ms: None,
            fps_source: None,
            watts: w,
        }
    }

    // PORT-NOTE: the limit is a whole number by its type (TS also refused a fraction, with the same message as a
    // limit out of range).
    pub async fn set_frame_limit(
        &self,
        fps: impl Into<i64>,
    ) -> anyhow::Result<OverlayExtrasStatus> {
        let fps: i64 = fps.into();
        let inner = &self.inner;
        if !(0..=FRAME_LIMIT_MAX).contains(&fps) {
            return Err(anyhow!(t_main(
                "mainOverlay.extras.frameLimitRange",
                Some(&translate_vars! { "max" => FRAME_LIMIT_MAX }),
            )));
        }
        if !inner.rtss_tiles {
            return Err(anyhow!(not_verified()));
        }
        if !inner.in_session() {
            return Err(anyhow!(start_game()));
        }
        let picked: anyhow::Result<()> = inner
            .serial(async {
                let r = inner.rtss_status(true).await;
                if let Some(why) = truthy(inner.write_reason(&r).await) {
                    return Err(anyhow!(why));
                }
                let t = match inner.resolve_target(true, true).await {
                    Resolved::Target(t) => t,
                    Resolved::None { reason } => return Err(anyhow!(reason)),
                };
                // An explicit pick sticks: sync goes off first (its change is not re-applied: this write replaces
                // it).
                if inner.perf().sync_fps_to_refresh {
                    inner.update_seen(
                        |seen| seen.sync = false,
                        PerformanceSettingsPatch {
                            sync_fps_to_refresh: Some(false),
                            ..PerformanceSettingsPatch::default()
                        },
                    );
                }
                // Sync is off now: its limits on other games' exes go too.
                inner.unsync_all(Some(&t.key)).await;
                let stored = inner.store.get(&t.key);
                for old in inner.other_exes(&t, stored.as_ref()) {
                    if let Err(err) = inner.write_limit(&t.key, &old, 0).await {
                        inner
                            .log
                            .warn(format!("extras: taking the limit off {old}: {err}"));
                    }
                }
                inner.write_limit(&t.key, &t.exe, fps).await?;
                inner.store.set_synced(&t.key, None).await?;
                let pick = (fps != 0).then(|| GameExtras {
                    frame_limit: fps,
                    exe: t.exe.clone(),
                });
                inner.store.set(&t.key, pick).await?;
                inner.log.info(format!(
                    "extras: frame limit {} for {} (picked)",
                    if fps != 0 {
                        fps.to_string()
                    } else {
                        "off".to_string()
                    },
                    t.exe
                ));
                Ok(())
            })
            .await;
        picked?;
        Ok(inner.changed().await)
    }

    pub async fn set_sync(&self, enabled: bool) -> anyhow::Result<OverlayExtrasStatus> {
        let inner = &self.inner;
        if enabled && !inner.rtss_tiles {
            return Err(anyhow!(not_verified()));
        }
        if inner.perf().sync_fps_to_refresh != enabled {
            inner.update_seen(
                |seen| seen.sync = enabled,
                PerformanceSettingsPatch {
                    sync_fps_to_refresh: Some(enabled),
                    ..PerformanceSettingsPatch::default()
                },
            );
            // On: the display's rate; off: the game's own choice again (0 puts back what was there).
            inner
                .serial(inner.apply_current(if enabled { "sync on" } else { "sync off" }))
                .await;
        }
        Ok(inner.changed().await)
    }

    // PORT-NOTE: the level is one of the four by its type (TS refused anything else with 'Not a performance overlay
    // level').
    pub async fn set_perf_overlay(
        &self,
        level: PerfOverlayLevel,
    ) -> anyhow::Result<OverlayExtrasStatus> {
        let inner = &self.inner;
        if level != PerfOverlayLevel::Off && !inner.osd_tile {
            return Err(anyhow!(not_verified()));
        }
        if inner.perf().perf_overlay != level {
            inner.update_seen(
                |seen| seen.level = level,
                PerformanceSettingsPatch {
                    perf_overlay: Some(level),
                    ..PerformanceSettingsPatch::default()
                },
            );
        }
        inner.sync_osd().await;
        Ok(inner.changed().await)
    }

    pub async fn set_auto_hdr(&self, enabled: bool) -> anyhow::Result<OverlayExtrasStatus> {
        let inner = &self.inner;
        // Only during a session: Windows' own value comes back at its end.
        if !inner.in_session() {
            return Err(anyhow!(start_game()));
        }
        inner.hdr.clear();
        let state = inner.hdr.get().await.ok().flatten();
        if state.is_some_and(|state| !state.enabled) {
            return Err(anyhow!(hdr_off()));
        }
        let written: anyhow::Result<()> = inner
            .serial(async {
                let rec = inner.store.auto_hdr();
                let before = match rec.before {
                    Some(before) => before,
                    None => inner.auto_hdr.read().await?,
                };
                inner
                    .store
                    .set_auto_hdr(AutoHdrRecord {
                        want: Some(enabled),
                        before: Some(before),
                    })
                    .await?;
                inner.auto_hdr.write(enabled).await
            })
            .await;
        written?;
        inner.auto_hdr_value.clear();
        inner.log.info(format!(
            "extras: Auto HDR {} (until the game ends)",
            if enabled { "on" } else { "off" }
        ));
        Ok(inner.changed().await)
    }

    pub async fn set_cpu_boost(&self, enabled: bool) -> anyhow::Result<OverlayExtrasStatus> {
        let inner = &self.inner;
        let p = inner.perf();
        let active = inner.performance.status().active;
        let current = cpu_boost_status(&p, active);
        let (active, profile) = match active.and_then(|a| a.profile_id().map(|id| (a, id))) {
            Some(found) if current.available => found,
            _ => {
                return Err(anyhow!(truthy(current.reason)
                    .unwrap_or_else(|| tr("mainOverlay.extras.cpuBoostLocked"))))
            }
        };
        let update = |patch: PerformanceSettingsPatch| {
            inner.settings.update(SettingsPatch {
                performance: Some(patch),
                ..SettingsPatch::default()
            });
        };
        match BoostPresetId::from_profile(profile) {
            // Custom: its own boost.
            None => {
                let mut profiles = p.profiles.clone();
                if let Some(custom) = profiles.get_mut(&PowerProfileId::Custom) {
                    custom.cpu_boost = enabled;
                }
                update(PerformanceSettingsPatch {
                    profiles: Some(profiles),
                    ..PerformanceSettingsPatch::default()
                });
            }
            Some(preset) => {
                // The overrides with this one set (the settings merge it into the ones there).
                let mut overrides = p.boost_overrides.clone();
                overrides.insert(preset, enabled);
                let set_override = PerformanceSettingsPatch {
                    boost_overrides: Some(overrides),
                    ..PerformanceSettingsPatch::default()
                };
                let own = p.profiles.get(&profile).map(|config| config.cpu_boost);
                if Some(enabled) == own {
                    // Back to the preset's own value: the override goes.
                    let removed = inner.settings.mutate(Box::new(move |s: &mut Settings| {
                        s.performance.boost_overrides.shift_remove(&preset);
                    }));
                    if removed.is_none() {
                        update(set_override);
                    }
                } else {
                    update(set_override);
                }
            }
        }
        // The performance service puts the profile in effect again (powercfg PERFBOOSTMODE) from the settings change.
        inner.log.info(format!(
            "extras: CPU boost {} ({})",
            if enabled { "on" } else { "off" },
            active.as_str()
        ));
        Ok(inner.changed().await)
    }

    /// suite.set_display_mode calls this after a successful change (sync re-applies).
    pub async fn display_changed(&self) {
        let inner = &self.inner;
        inner.display.clear();
        inner.hdr.clear();
        if inner.sync_on() && inner.in_session() {
            inner.serial(inner.apply_current("display changed")).await;
        }
        inner.emit_soon();
    }

    /// Before the power helper is removed: every RivaTuner profile PlayOut changed is put back through it, then the
    /// frame limits and sync records are forgotten. Never throws (without a helper the helper keeps its records for
    /// later).
    pub async fn before_helper_removed(&self) {
        let inner = &self.inner;
        inner
            .serial(async {
                if !inner.performance.rtss_helper().await.unwrap_or(false) {
                    return;
                }
                let restored: anyhow::Result<i64> = async {
                    let n = inner.rtss.restore_all().await?;
                    inner.store.clear().await?;
                    Ok(n)
                }
                .await;
                match restored {
                    Ok(n) => {
                        inner.state.lock().self_excluded = false;
                        inner.log.info(format!(
                            "extras: {n} RivaTuner profile(s) put back before the power helper is removed"
                        ));
                    }
                    // The helper's own record stays (the removal keeps it), so a later install can still put them
                    // back.
                    Err(err) => inner.log.warn(format!(
                        "extras: putting RivaTuner profiles back: {err}"
                    )),
                }
            })
            .await;
        inner.emit_soon();
    }

    pub async fn dispose(&self) {
        let inner = &self.inner;
        let unsubs = {
            let mut state = inner.state.lock();
            if state.disposed {
                return;
            }
            state.disposed = true;
            std::mem::take(&mut state.unsubs)
        };
        for unsub in unsubs {
            unsub();
        }
        inner.stop_hook_wait();
        inner.stop_release_retry();
        inner.sync_leftover_retry();
        let timer = {
            let mut state = inner.state.lock();
            state.osd_shown = false;
            state.osd_timer.take()
        };
        inner.clear_timer(timer);
        if let Err(err) = inner.rtss.osd_release().await {
            inner.log.warn(format!("extras: releasing the OSD: {err}"));
        }
        let _ = inner.rtss.dispose().await;
    }
}
