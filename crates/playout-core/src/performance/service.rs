//! The overlay's Power section (docs/home-overlay.md, Power profiles). Applies a profile's no-driver settings
//! (profiles.rs) and, with settings.performance.useWatts and a ready backend, its watts (backends.rs), only while a
//! game PlayOut launched runs (a session). At session:started the game's own profile (settings.performance.perGame)
//! or else the default goes on; at session:ended Windows' own settings and watts come back ('none'). Outside
//! sessions nothing is put in effect, no watts are written and the power helper is asked for nothing but putting
//! back watts a session (or a crash) left when that did not work at once (retried on HELPER_RECHECK_MS, backing
//! off): a game started outside PlayOut runs on Windows' own settings. Watts are written again every 30 s while set
//! and after resume (both only during a session), because Intel DTT, OEM tools and sleep put their own limits back.
//!
//! Dynamic TDP ('dynamic', with a ready power helper of protocol 2): during a game the helper measures the game's
//! frame rate (its own PresentMon) and dynamic.rs moves the watts once a second to hold the target; the no-driver
//! part stays neutral (DYNAMIC_NEUTRAL). Outside games it leaves Windows' own settings and watts be (as 'none'). The
//! default profile 'auto' (the factory default) is Dynamic TDP when the helper is ready, else 'none'. With a ready
//! helper the fallback profiles (Silent, Balanced, Performance) are not offered: one saved before the helper (the
//! default, a game's own, or the one in effect) runs as Dynamic TDP, so nothing hidden applies.
//!
//! PORT-NOTE: how the single-threaded TypeScript maps here. The closure state of `createPerformanceService` is one
//! `State` behind a mutex that is never held across an await; the promise queue (`serial`) is a chain of tasks, each
//! started (`tokio::spawn`) when it is queued and run when the one before it has ended, so work queued by an event,
//! a timer or a caller keeps its order and runs to its end whether or not anyone waits for it, as a JS promise does.

use std::any::Any;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use anyhow::anyhow;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::api::{ApplyPowerProfileChoice, ApplyPowerProfileOptions, Unsubscribe};
use playout_shared::defaults::default_settings;
use playout_shared::memory::MemorySystemTier;
use playout_shared::overlay::{
    DynamicTdpStatus, DynamicTdpStatusState, PerformanceStatus, PerformanceStatusSource,
    PowerChoice, PowerHelperState, PowerProfileConfig, PowerProfileId, WattsBackendStatus,
    WattsBackendStatusState, WindowsPowerMode, DYNAMIC_FPS,
};
use playout_shared::overlay_extras::BoostPresetId;
use playout_shared::translate_vars;
use playout_shared::types::{
    GameUserDataPatch, GameUserDataPerformance, GameUserPatch, PerformanceSettings,
    PerformanceSettingsDefaultProfile, PlayOutEvent, PlayOutEventName, PowerMode, Settings,
};
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch, OnceCell};

use super::asus::asus_caps;
use super::backends::{
    asus_watts_backend, choose_watts_method, helper_watts_backend, is_helper_outdated_message,
    unsupported_message, HelperBackendDeps, WattsBackend, WattsMethod,
};
use super::dynamic::{
    create_dynamic_state, dynamic_limits, dynamic_step, DynamicConfig, DynamicState,
    DynamicUserLimits, WattsLimits, ASUS_MIN_WRITE_MS, DYNAMIC_DEFAULTS, DYNAMIC_TICK_MS,
};
use super::helper::protocol::{
    HelperMemoryResult, MemoryTrimOptions, RtssLimitResult, HELPER_FPS_VERSION,
    HELPER_MEMORY_VERSION, HELPER_RTSS_VERSION,
};
use super::helper_client::{
    create_helper_client, HelperClient, HelperClientDeps, HelperClientFeature, RtssRestoreResult,
    RtssSelfResult,
};
use super::install::{
    helper_install_state, install_helper as install_helper_files,
    remove_helper as remove_helper_files, resolve_helper_dir, HelperInstallState, HelperModule,
    InstallDeps, InstallResult, RemoveHelperDeps,
};
use super::limits::{resolve_limits, WattsRange};
use super::native::{create_perf_native, PerfNative, PERF_NATIVE_INIT};
use super::profiles::{create_profile_applier, ProfileApplier, ProfileDeps};
use crate::emulator_setup::download::HttpDeps;
use crate::events::EventBus;
use crate::i18n::t_main;
use crate::launcher::types::LauncherService;
use crate::logger::Logger;
use crate::main_process::{catch_panic_async, spawn_awaited_on};
use crate::overlay::suite::OverlaySuiteLibrary;
use crate::rtss::service::RtssHelper;
use crate::store::settings_store::SettingsStore;
use crate::system::power::{exec_command, CommandResult, CommandRunner};
use crate::system::ps_worker::{create_ps_worker, PsRunner, PsWorkerOptions};

pub const WATTS_REAPPLY_MS: u64 = 30_000;
/// How long the helper gets to open its pipe after an install started its task.
pub const HELPER_START_MS: u64 = 20_000;
/// How often the game's processes are looked up again while no frames come, ms.
pub const FPS_PID_RESCAN_MS: i64 = 5_000;
/// ... and while frames come (a game may start more processes), ms.
pub const FPS_PID_REFRESH_MS: i64 = 15_000;
/// PresentMon that keeps stopping (or failing to start) for the same processes: the waits before the 1st, 2nd and
/// every later restart, ms. Frames arriving or other processes to measure start over.
pub const FPS_RESTART_BACKOFF_MS: [i64; 3] = [5_000, 15_000, 60_000];
/// A ready helper that fails this many status reads in a row is taken as gone (one read can time out under a game's
/// load, and Dynamic TDP's own tick rides that out). Fewer leave the choice in effect as it is.
pub const HELPER_LOSS_READS: u32 = 3;
/// How often the helper is asked again on its own while the choice in effect waits for it (or a ready helper missed
/// a read), ms: Dynamic TDP comes back once it answers again, with the overlay open or not.
pub const HELPER_RECHECK_MS: u64 = 45_000;
/// The longest the recheck backs off to, in HELPER_RECHECK_MS ticks (6 minutes).
pub const HELPER_RECHECK_MAX_EVERY: u32 = 8;

/// The no-driver part while Dynamic TDP runs: neutral, so the watts alone decide.
pub const DYNAMIC_NEUTRAL: PowerProfileConfig = PowerProfileConfig {
    power_mode: WindowsPowerMode::Balanced,
    cpu_max_percent: 100.0,
    cpu_boost: true,
    watts: None,
    boost_watts: None,
};

/// What can be put in effect (a profile, Dynamic TDP, Windows' own, or 'auto').
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Choice {
    Profile(PowerChoice),
    None,
    Auto,
}

impl Choice {
    fn as_str(&self) -> &'static str {
        match self {
            Choice::Profile(profile) => profile.as_str(),
            Choice::None => "none",
            Choice::Auto => "auto",
        }
    }
}

impl From<PerformanceSettingsDefaultProfile> for Choice {
    fn from(profile: PerformanceSettingsDefaultProfile) -> Self {
        match profile {
            PerformanceSettingsDefaultProfile::None => Choice::None,
            PerformanceSettingsDefaultProfile::Auto => Choice::Auto,
            other => match other.as_power_choice() {
                Some(choice) => Choice::Profile(choice),
                None => Choice::None,
            },
        }
    }
}

impl From<ApplyPowerProfileChoice> for Choice {
    fn from(profile: ApplyPowerProfileChoice) -> Self {
        match profile {
            ApplyPowerProfileChoice::None => Choice::None,
            ApplyPowerProfileChoice::Profile(choice) => Choice::Profile(choice),
        }
    }
}

/// `PerformanceStatus['source']`.
type Source = Option<PerformanceStatusSource>;

/// A saved choice whose effect depends on the helper, and whether the helper was ready when it went in effect.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Chosen {
    choice: Choice,
    why: Source,
    ready: bool,
}

/// What `PerformanceIo::set_interval` answers and `clear_interval` takes back (TS: `unknown`).
pub type IntervalHandle = Arc<dyn Any + Send + Sync>;

pub type UserSidFn = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<String>> + Send + Sync>;
pub type HelperStateFn = Arc<
    dyn Fn(HelperModule) -> BoxFuture<'static, anyhow::Result<HelperInstallState>> + Send + Sync,
>;
pub type HelperClientFn =
    Arc<dyn Fn(String) -> anyhow::Result<Arc<dyn HelperClient>> + Send + Sync>;
pub type InstallFn = Arc<
    dyn Fn(HelperModule, String) -> BoxFuture<'static, anyhow::Result<InstallResult>> + Send + Sync,
>;
pub type RemoveFn =
    Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<InstallResult>> + Send + Sync>;
pub type SetIntervalFn =
    Arc<dyn Fn(Arc<dyn Fn() + Send + Sync>, u64) -> IntervalHandle + Send + Sync>;
pub type ClearIntervalFn = Arc<dyn Fn(IntervalHandle) + Send + Sync>;

#[derive(Clone)]
pub struct PerformanceIo {
    pub native: Arc<dyn PerfNative>,
    pub run: CommandRunner,
    pub user_sid: UserSidFn,
    pub helper_state: HelperStateFn,
    pub helper_client: HelperClientFn,
    pub install: InstallFn,
    pub remove: RemoveFn,
    pub set_interval: SetIntervalFn,
    pub clear_interval: ClearIntervalFn,
    /// Tests: the clock Dynamic TDP runs on (default: the system clock, epoch milliseconds).
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Disposes what the default io started (the PowerShell worker).
    pub dispose: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// `Partial<PerformanceIo>`: what is given replaces the default io's.
#[derive(Clone, Default)]
pub struct PartialPerformanceIo {
    pub native: Option<Arc<dyn PerfNative>>,
    pub run: Option<CommandRunner>,
    pub user_sid: Option<UserSidFn>,
    pub helper_state: Option<HelperStateFn>,
    pub helper_client: Option<HelperClientFn>,
    pub install: Option<InstallFn>,
    pub remove: Option<RemoveFn>,
    pub set_interval: Option<SetIntervalFn>,
    pub clear_interval: Option<ClearIntervalFn>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub dispose: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl From<PerformanceIo> for PartialPerformanceIo {
    fn from(io: PerformanceIo) -> Self {
        PartialPerformanceIo {
            native: Some(io.native),
            run: Some(io.run),
            user_sid: Some(io.user_sid),
            helper_state: Some(io.helper_state),
            helper_client: Some(io.helper_client),
            install: Some(io.install),
            remove: Some(io.remove),
            set_interval: Some(io.set_interval),
            clear_interval: Some(io.clear_interval),
            now: io.now,
            dispose: io.dispose,
        }
    }
}

impl PartialPerformanceIo {
    /// The io itself when nothing is missing from it (TS `ioComplete`): the default io (a PowerShell worker) is
    /// only built when something is.
    fn complete(&self) -> Option<PerformanceIo> {
        Some(PerformanceIo {
            native: self.native.clone()?,
            run: self.run.clone()?,
            user_sid: self.user_sid.clone()?,
            helper_state: self.helper_state.clone()?,
            helper_client: self.helper_client.clone()?,
            install: self.install.clone()?,
            remove: self.remove.clone()?,
            set_interval: self.set_interval.clone()?,
            clear_interval: self.clear_interval.clone()?,
            now: self.now.clone(),
            dispose: self.dispose.clone(),
        })
    }

    /// `{ ...defaults, ...self }`.
    fn over(self, defaults: PerformanceIo) -> PerformanceIo {
        PerformanceIo {
            native: self.native.unwrap_or(defaults.native),
            run: self.run.unwrap_or(defaults.run),
            user_sid: self.user_sid.unwrap_or(defaults.user_sid),
            helper_state: self.helper_state.unwrap_or(defaults.helper_state),
            helper_client: self.helper_client.unwrap_or(defaults.helper_client),
            install: self.install.unwrap_or(defaults.install),
            remove: self.remove.unwrap_or(defaults.remove),
            set_interval: self.set_interval.unwrap_or(defaults.set_interval),
            clear_interval: self.clear_interval.unwrap_or(defaults.clear_interval),
            now: self.now.or(defaults.now),
            dispose: self.dispose.or(defaults.dispose),
        }
    }
}

/// The settings as the service reads them (TS: the inline `settings: { get, onChange }`). The settings store is one.
pub trait PerformanceSettingsStore: Send + Sync {
    fn get(&self) -> Settings;
    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe;
}

impl PerformanceSettingsStore for SettingsStore {
    fn get(&self) -> Settings {
        SettingsStore::get(self)
    }

    fn on_change(&self, listener: Arc<dyn Fn(&Settings) + Send + Sync>) -> Unsubscribe {
        SettingsStore::on_change(self, move |settings: &Settings| listener(settings))
    }
}

/// Not used any more (see [`PerformanceServiceDeps::set_power_mode`]).
pub type SetPowerModeFn =
    Arc<dyn Fn(PowerMode) -> BoxFuture<'static, anyhow::Result<()>> + Send + Sync>;

/// PORT-NOTE: `library` and `launcher` were inline object types in TS (`{ getGame, updateGame }`,
/// `{ running, gameProcesses? }`); here they are the traits the rest of the core already passes around for the same
/// two objects (the overlay suite's library, the launcher service), which have these methods.
#[derive(Clone)]
pub struct PerformanceServiceDeps {
    pub settings: Arc<dyn PerformanceSettingsStore>,
    pub library: Arc<dyn OverlaySuiteLibrary>,
    /// `running()`, and `game_processes()`: the running game's live processes (spawned tree, or matched by image
    /// names): what Dynamic TDP measures.
    pub launcher: Arc<dyn LauncherService>,
    pub events: Arc<EventBus>,
    pub log: Logger,
    /// PlayOut's data folder: performance\before.json and the helper downloads go under it.
    pub data_dir: PathBuf,
    /// Not used any more: profiles set the power mode overlay of AC and DC by GUID themselves (profiles.rs), which
    /// `powercfg /overlaysetactive` (current source only) cannot. Kept so existing callers still type-check.
    pub set_power_mode: Option<SetPowerModeFn>,
    pub io: Option<PartialPerformanceIo>,
}

/// The helper operation the memory cleanup uses (performance/memory/service.rs).
#[async_trait]
pub trait MemoryHelper: Send + Sync {
    /// `HelperClient::memory_trim`.
    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult>;
}

/// How often rtss_helper() asks a helper that was not ready again, ms.
pub const RTSS_HELPER_RECHECK_MS: i64 = 30_000;

/// A preset's config with the overlay's CPU boost override (settings.performance.boostOverrides); Custom as it is.
pub fn profile_config(p: &PerformanceSettings, profile: PowerProfileId) -> PowerProfileConfig {
    let config = match p.profiles.get(&profile) {
        Some(config) => config.clone(),
        // Not reachable with settings from the store (every profile is there after normalizing): the factory's.
        None => default_settings()
            .performance
            .profiles
            .get(&profile)
            .cloned()
            .unwrap_or(DYNAMIC_NEUTRAL),
    };
    let Some(preset) = BoostPresetId::from_profile(profile) else {
        return config;
    };
    match p.boost_overrides.get(&preset) {
        Some(&boost) if boost != config.cpu_boost => PowerProfileConfig {
            cpu_boost: boost,
            ..config
        },
        _ => config,
    }
}

const SID_SCRIPT: &str = "[Security.Principal.WindowsIdentity]::GetCurrent().User.Value";

/// `setInterval` / `clearInterval` of the default io: a task that calls `f` every `ms`.
fn default_set_interval(f: Arc<dyn Fn() + Send + Sync>, ms: u64) -> IntervalHandle {
    let task = tokio::spawn(async move {
        let period = std::time::Duration::from_millis(ms.max(1));
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            f();
        }
    });
    Arc::new(task.abort_handle())
}

fn default_clear_interval(handle: IntervalHandle) {
    if let Some(task) = handle.downcast_ref::<tokio::task::AbortHandle>() {
        task.abort();
    }
}

fn default_io(deps: &PerformanceServiceDeps) -> PerformanceIo {
    // Its PowerShell host closes after 5 minutes unused (a game's power profile and Dynamic TDP keep it busy, so in
    // practice while PlayOut rests) and starts again with the next call.
    let worker = Arc::new(create_ps_worker(PsWorkerOptions {
        log: deps.log.clone(),
        init: Some(PERF_NATIVE_INIT.to_string()),
        exe: None,
        idle_ms: Some(5 * 60_000),
        keep_warm: None,
    }));
    let runner: Arc<dyn PsRunner> = worker.clone();
    // Resolved like the elevated scripts do (the known folder), never from %ProgramData%; read-only use here.
    // A failed lookup is not kept: the next call asks again.
    let helper_dir: Arc<OnceCell<PathBuf>> = Arc::new(OnceCell::new());
    let cache_dir = deps.data_dir.join("performance").join("downloads");
    let user_sid: UserSidFn = {
        let runner = runner.clone();
        Arc::new(move || {
            let runner = runner.clone();
            async move {
                let sid = runner.run(SID_SCRIPT, None).await?;
                match sid.as_str() {
                    Some(sid) if !sid.is_empty() => Ok(sid.to_string()),
                    _ => Err(anyhow!(t_main("mainPerformance.windowsUser", None))),
                }
            }
            .boxed()
        })
    };
    let helper_state: HelperStateFn = {
        let (runner, user_sid) = (runner.clone(), user_sid.clone());
        Arc::new(move |module: HelperModule| {
            let (runner, user_sid, helper_dir) =
                (runner.clone(), user_sid.clone(), helper_dir.clone());
            async move {
                let dir = helper_dir
                    .get_or_try_init(|| async {
                        resolve_helper_dir(runner.as_ref()).await.map(PathBuf::from)
                    })
                    .await?
                    .clone();
                let sid = user_sid().await?;
                Ok(helper_install_state(&dir, module, Some(&sid)).await)
            }
            .boxed()
        })
    };
    let helper_client: HelperClientFn = {
        let log = deps.log.clone();
        Arc::new(move |sid: String| {
            create_helper_client(HelperClientDeps {
                sid,
                log: log.clone(),
                ..HelperClientDeps::default()
            })
        })
    };
    let install: InstallFn = {
        let log = deps.log.clone();
        Arc::new(move |module: HelperModule, sid: String| {
            let deps = InstallDeps {
                http: HttpDeps::new(log.clone()),
                cache_dir: cache_dir.clone(),
                user_sid: sid,
                run: None,
                env: None,
                run_elevated: None,
                presentmon: None,
            };
            async move { Ok(install_helper_files(&deps, module).await) }.boxed()
        })
    };
    let remove: RemoveFn = {
        let log = deps.log.clone();
        Arc::new(move || {
            let deps = RemoveHelperDeps {
                run_elevated: None,
                log: log.clone(),
            };
            async move { Ok(remove_helper_files(&deps).await) }.boxed()
        })
    };
    let run: CommandRunner = Arc::new(
        |file: &str, args: &[String], timeout_ms: u64| -> BoxFuture<'static, CommandResult> {
            let (file, args) = (file.to_string(), args.to_vec());
            async move { exec_command(&file, &args, timeout_ms).await }.boxed()
        },
    );
    PerformanceIo {
        native: Arc::new(create_perf_native(runner)),
        run,
        user_sid,
        helper_state,
        helper_client,
        install,
        remove,
        set_interval: Arc::new(default_set_interval),
        clear_interval: Arc::new(default_clear_interval),
        now: None,
        dispose: Some(Arc::new(move || worker.dispose())),
    }
}

/// Silent, Balanced, Performance: the profiles offered only without a ready power helper.
fn is_fallback(choice: Choice) -> bool {
    matches!(
        choice,
        Choice::Profile(PowerChoice::Silent | PowerChoice::Balanced | PowerChoice::Performance)
    )
}

/// `err.message`.
fn error_text(err: &anyhow::Error) -> String {
    err.to_string()
}

fn checking() -> WattsBackendStatus {
    WattsBackendStatus {
        state: WattsBackendStatusState::Unsupported,
        method: None,
        cpu: None,
        min_watts: None,
        max_watts: None,
        current_watts: None,
        helper_version: None,
        message: Some(t_main("mainPerformance.watts.checking", None)),
    }
}

/// `JSON.stringify(value)`, for telling whether something changed.
fn json_key<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn clamp_fps(n: f64) -> i64 {
    let rounded = if n.is_finite() {
        js_round(n)
    } else {
        DYNAMIC_FPS.default as f64
    };
    (rounded as i64).clamp(DYNAMIC_FPS.min, DYNAMIC_FPS.max)
}

/// `result.ok ? undefined : result.message`.
fn install_error(result: &InstallResult) -> Option<String> {
    match result {
        InstallResult::Ok => None,
        InstallResult::Failed { message, .. } => Some(message.clone()),
    }
}

/// The limits PlayOut wrote and keeps writing.
#[derive(Debug, Clone, Copy, PartialEq)]
struct WattsSet {
    watts: Option<f64>,
    boost_watts: Option<f64>,
}

/// Dynamic TDP while it runs (a game session with 'dynamic' in effect).
struct Dynamic {
    /// Which run this is: a tick that finds another one (or none) in its place stops (TS `dyn !== d`).
    id: u64,
    state: DynamicState,
    device: WattsLimits,
    timer: Option<IntervalHandle>,
    pids: Vec<i64>,
    measuring: bool,
    last_scan: i64,
    last_frame_at: Option<i64>,
    status: DynamicTdpStatus,
    last_emitted: String,
    failures: u32,
    /// PresentMon stops (or fails to start) in a row for the same pids, and when the next start may be.
    fps_fails: u32,
    fps_retry_at: i64,
}

struct State {
    active: Option<PowerChoice>,
    source: Source,
    /// The PlayOut-launched game whose session is running; None outside sessions (nothing is in effect then).
    game_id: Option<String>,
    helper: Option<PowerHelperState>,
    /// Dynamic TDP's target from an overlay pick without "Use for <game>" (until Settings change it or the game
    /// ends).
    manual_target: Option<i64>,
    /// Status reads in a row a ready helper did not answer (an error, not 'missing' or 'outdated'); see
    /// HELPER_LOSS_READS.
    helper_misses: u32,
    /// The HELPER_RECHECK_MS timer, while it is needed.
    recheck_timer: Option<IntervalHandle>,
    /// The recheck asks the helper every `recheck_every` ticks (backing off while nothing changes).
    recheck_every: u32,
    recheck_ticks: u32,
    /// The choice last put in effect as it was saved, when what it does depends on the helper ('auto', 'dynamic', a
    /// fallback profile), and whether the helper was ready then. Whenever that changes (installed, started, watts
    /// turned on; removed, crashed, outdated, watts turned off) re_effect puts the choice in effect again.
    chosen: Option<Chosen>,
    /// Fallback profiles already logged as running as Dynamic TDP (logged once each).
    logged_as_dynamic: HashSet<Choice>,
    /// Windows' own settings ('none') were picked by hand: a watts on/off change in Settings leaves them be.
    manual_none: bool,
    dynamic: Option<Dynamic>,
    next_dynamic_id: u64,
    error: Option<String>,
    watts: WattsBackendStatus,
    client: Option<Arc<dyn HelperClient>>,
    sid: Option<String>,
    /// The limits PlayOut wrote and keeps writing; None when PlayOut leaves watts alone.
    watts_set: Option<WattsSet>,
    /// Watts PlayOut wrote (or a crash left) may still be in force and were not put back yet: set by every write,
    /// cleared only by a restore that worked. Independent of watts_set (cleared when the helper misses a read or
    /// Dynamic TDP starts over), so a session's end always gives the watts back. Kept on disk (watts-pending) so a
    /// crash or a failed restore is retried at the next start; outside sessions a failed restore is retried by the
    /// recheck timer.
    watts_written: bool,
    timer: Option<IntervalHandle>,
    unsubs: Vec<Unsubscribe>,
    /// `JSON.stringify` of the performance settings last seen, and those settings.
    last_perf: String,
    last_perf_settings: Option<PerformanceSettings>,
    disposed: bool,
    /// When rtss_helper() or memory_helper() last asked a helper that was not ready.
    rtss_checked_at: Option<i64>,
    /// The end of the queue: done when the work queued last has ended.
    queue: Option<oneshot::Receiver<()>>,
}

struct Inner {
    deps: PerformanceServiceDeps,
    log: Logger,
    io: OnceLock<PerformanceIo>,
    profiles: OnceLock<ProfileApplier>,
    /// Unset: not looked at yet (TS `undefined`); `None` inside: this PC has no watts method.
    backend: OnceCell<Option<Arc<dyn WattsBackend>>>,
    pending_file: PathBuf,
    state: Mutex<State>,
    /// How much queued work has not ended yet.
    busy: watch::Sender<usize>,
    /// The runtime the service was made in: a settings change or an event can come from a thread outside it (the
    /// UI's), and the work it queues must still run.
    runtime: Option<Handle>,
    /// The service's own handle on itself, for timers and queued work.
    me: Weak<Inner>,
}

/// Counts one piece of queued work until it ends (or is dropped).
struct Busy(watch::Sender<usize>);

impl Busy {
    fn new(busy: &watch::Sender<usize>) -> Self {
        busy.send_modify(|n| *n += 1);
        Busy(busy.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// What [`create_performance_service`] makes (the TS `PerformanceService` interface and the closures behind it).
pub struct PerformanceService {
    inner: Arc<Inner>,
}

pub fn create_performance_service(deps: PerformanceServiceDeps) -> PerformanceService {
    let (busy, _) = watch::channel(0usize);
    let pending_file = deps.data_dir.join("performance").join("watts-pending");
    let io = OnceLock::new();
    // Only build the default io (a PowerShell worker) when something is missing from deps.io.
    if let Some(complete) = deps.io.as_ref().and_then(PartialPerformanceIo::complete) {
        let _ = io.set(complete);
    }
    let inner = Arc::new_cyclic(|me| Inner {
        log: deps.log.clone(),
        deps,
        io,
        profiles: OnceLock::new(),
        backend: OnceCell::new(),
        pending_file,
        state: Mutex::new(State {
            active: None,
            source: None,
            game_id: None,
            helper: None,
            manual_target: None,
            helper_misses: 0,
            recheck_timer: None,
            recheck_every: 1,
            recheck_ticks: 0,
            chosen: None,
            logged_as_dynamic: HashSet::new(),
            manual_none: false,
            dynamic: None,
            next_dynamic_id: 1,
            error: None,
            watts: checking(),
            client: None,
            sid: None,
            watts_set: None,
            watts_written: false,
            timer: None,
            unsubs: Vec::new(),
            last_perf: String::new(),
            last_perf_settings: None,
            disposed: false,
            rtss_checked_at: None,
            queue: None,
        }),
        busy,
        runtime: Handle::try_current().ok(),
        me: me.clone(),
    });
    PerformanceService { inner }
}

impl Inner {
    /// The service itself, for work that outlives the call (queued work, timers).
    fn arc(&self) -> Arc<Inner> {
        self.me
            .upgrade()
            .expect("the performance service is alive while its own methods run")
    }

    fn io(&self) -> &PerformanceIo {
        self.io.get_or_init(|| {
            self.deps
                .io
                .clone()
                .unwrap_or_default()
                .over(default_io(&self.deps))
        })
    }

    fn profiles(&self) -> &ProfileApplier {
        self.profiles.get_or_init(|| {
            let io = self.io();
            create_profile_applier(ProfileDeps {
                native: io.native.clone(),
                run: io.run.clone(),
                state_file: self.deps.data_dir.join("performance").join("before.json"),
                log: self.log.clone(),
                now: None,
            })
        })
    }

    /// Every change goes through one queue: powercfg, the firmware and the helper never see two at once. The work
    /// is queued (and will run) whether or not the answer is awaited.
    fn serial<T, F>(&self, work: F) -> impl Future<Output = anyhow::Result<T>> + Send + 'static
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let runtime = Handle::try_current()
            .ok()
            .or_else(|| self.runtime.clone())
            .expect("the performance service is made or used inside a tokio runtime");
        let (done, next) = oneshot::channel::<()>();
        let before = self.state.lock().queue.replace(next);
        let busy = Busy::new(&self.busy);
        let log = self.log.clone();
        let task = spawn_awaited_on(&runtime, async move {
            let _busy = busy;
            // Ends when the work before this one ended, whichever way (its sender is dropped then).
            if let Some(before) = before {
                let _ = before.await;
            }
            let out = match catch_panic_async(work).await {
                Ok(out) => out,
                Err(panic) => {
                    // Told here: most callers wait for no answer (TS `void serial(...).catch(log)`).
                    log.warn(format!(
                        "performance: {}",
                        playout_shared::panics::panic_text(&*panic)
                    ));
                    std::panic::resume_unwind(panic)
                }
            };
            drop(done);
            out
        });
        async move {
            task.await
                .map_err(|err| anyhow!("performance: queued work did not end: {err}"))
        }
    }

    /// [`Inner::serial`] for work that can fail: one Result for both.
    fn serial_try<T, F>(&self, work: F) -> impl Future<Output = anyhow::Result<T>> + Send + 'static
    where
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        self.serial(work).map(|done| done.and_then(|result| result))
    }

    /// Queued work nobody waits for: a failure is logged (TS `void serial(...).catch(failed)`).
    fn background<T, F>(&self, work: F)
    where
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let log = self.log.clone();
        drop(self.serial(async move {
            if let Err(err) = work.await {
                log.warn(format!("performance: {}", error_text(&err)));
            }
        }));
    }

    fn perf(&self) -> PerformanceSettings {
        self.deps.settings.get().performance
    }

    fn now(&self) -> i64 {
        match &self.io().now {
            Some(now) => now(),
            None => chrono::Utc::now().timestamp_millis(),
        }
    }

    /// The watts backend as known now: `None` when the PC was not looked at yet or has no method.
    fn backend_now(&self) -> Option<Arc<dyn WattsBackend>> {
        self.backend.get().cloned().flatten()
    }

    /// Dynamic TDP's target: the game's own (when its own profile is in effect), an overlay pick, else Settings.
    fn target_fps(&self) -> i64 {
        let (game_id, source, manual_target) = {
            let st = self.state.lock();
            (st.game_id.clone(), st.source, st.manual_target)
        };
        if let (Some(id), Some(PerformanceStatusSource::Game)) = (game_id, source) {
            let own = self
                .deps
                .library
                .get_game(&id)
                .and_then(|game| game.user.performance)
                .and_then(|performance| performance.target_fps);
            if let Some(own) = own {
                return clamp_fps(own as f64);
            }
        }
        clamp_fps(manual_target.unwrap_or_else(|| self.perf().dynamic.target_fps) as f64)
    }

    fn snapshot(&self) -> PerformanceStatus {
        let (active, source, game_id, helper, watts, error, dynamic) = {
            let st = self.state.lock();
            (
                st.active,
                st.source,
                st.game_id.clone(),
                st.helper,
                st.watts.clone(),
                st.error.clone(),
                st.dynamic.as_ref().map(|d| d.status.clone()),
            )
        };
        let own = game_id
            .as_deref()
            .and_then(|id| self.deps.library.get_game(id))
            .and_then(|game| game.user.performance);
        let saved = own.as_ref().map(|performance| performance.profile);
        // A fallback profile saved before the helper runs as Dynamic TDP with it (resolve), and shows so.
        let game_profile = saved.map(|saved| {
            if helper == Some(PowerHelperState::Ready) && is_fallback(Choice::Profile(saved)) {
                PowerChoice::Dynamic
            } else {
                saved
            }
        });
        let game_target_fps = own.as_ref().and_then(|performance| performance.target_fps);
        let dynamic = if active == Some(PowerChoice::Dynamic) {
            Some(dynamic.unwrap_or_else(|| DynamicTdpStatus {
                target_fps: self.target_fps(),
                state: DynamicTdpStatusState::Idle,
                fps: None,
                frame_time_ms: None,
                watts: None,
            }))
        } else {
            None
        };
        PerformanceStatus {
            active,
            source,
            game_id,
            game_profile,
            game_target_fps: if game_profile == Some(PowerChoice::Dynamic) {
                game_target_fps
            } else {
                None
            },
            watts,
            helper,
            dynamic,
            // TS `...(error ? { error } : {})`: an empty message is no error.
            error: error.filter(|error| !error.is_empty()),
        }
    }

    fn emit(&self) -> PerformanceStatus {
        let s = self.snapshot();
        self.deps
            .events
            .emit(PlayOutEvent::PerformanceStatus(s.clone()));
        self.sync_recheck();
        s
    }

    async fn get_sid(&self) -> anyhow::Result<String> {
        if let Some(sid) = self.state.lock().sid.clone() {
            return Ok(sid);
        }
        let sid = (self.io().user_sid)().await?;
        self.state.lock().sid = Some(sid.clone());
        Ok(sid)
    }

    async fn get_client(&self) -> anyhow::Result<Arc<dyn HelperClient>> {
        if let Some(client) = self.state.lock().client.clone() {
            return Ok(client);
        }
        let sid = self.get_sid().await?;
        let client = (self.io().helper_client)(sid)?;
        self.state.lock().client = Some(client.clone());
        Ok(client)
    }

    async fn detect(&self) -> anyhow::Result<Option<Arc<dyn WattsBackend>>> {
        let io = self.io();
        let read = io.native.read().await.ok();
        let caps = asus_caps(read.as_ref().and_then(|read| read.asus.as_ref()));
        let cpu = io.native.cpu().await.ok().flatten();
        let Some(plan) = choose_watts_method(&caps, cpu.as_ref()) else {
            return Ok(None);
        };
        if plan.method == WattsMethod::AsusWmi {
            return Ok(Some(asus_watts_backend(io.native.clone(), cpu)));
        }
        let Some(module) = plan.module else {
            return Err(anyhow!(
                "the {} watts method names no helper module",
                plan.method
            ));
        };
        let helper_state = io.helper_state.clone();
        let me = self.me.clone();
        Ok(Some(helper_watts_backend(HelperBackendDeps {
            plan,
            cpu,
            install_state: Arc::new(move || helper_state(module)),
            client: Arc::new(move || {
                me.upgrade()
                    .and_then(|inner| inner.state.lock().client.clone())
                    .ok_or_else(|| anyhow!(t_main("mainPerformance.helper.notConnected", None)))
            }),
        })))
    }

    async fn get_backend(&self) -> Option<Arc<dyn WattsBackend>> {
        self.backend
            .get_or_init(|| async {
                match self.detect().await {
                    Ok(backend) => backend,
                    Err(err) => {
                        self.log.warn(format!(
                            "performance: watts detection failed: {}",
                            error_text(&err)
                        ));
                        None
                    }
                }
            })
            .await
            .clone()
    }

    /// Dynamic TDP needs the helper (not ASUS firmware watts: the frame rate comes from the helper), answering with
    /// a watts method, protocol HELPER_FPS_VERSION or later, and watts on in Settings.
    fn helper_state_of(
        &self,
        b: Option<&Arc<dyn WattsBackend>>,
        w: &WattsBackendStatus,
    ) -> PowerHelperState {
        let Some(b) = b else {
            return PowerHelperState::None;
        };
        if b.method() == WattsMethod::AsusWmi || !self.perf().use_watts {
            return PowerHelperState::None;
        }
        if w.state == WattsBackendStatusState::NotInstalled {
            return if is_helper_outdated_message(w.message.as_deref()) {
                PowerHelperState::Outdated
            } else {
                PowerHelperState::Missing
            };
        }
        let Some(version) = w.helper_version else {
            return PowerHelperState::None;
        };
        if w.state != WattsBackendStatusState::Ready {
            return PowerHelperState::None;
        }
        if version >= HELPER_FPS_VERSION {
            PowerHelperState::Ready
        } else {
            PowerHelperState::Outdated
        }
    }

    /// Re-read the backend's status; `probe` starts the helper when it is installed. A ready helper that does not
    /// answer stays 'ready' until HELPER_LOSS_READS reads in a row missed (`confirm`: at once, as after removing it);
    /// 'missing', 'outdated', locked or watts off count at once.
    async fn refresh_watts(
        &self,
        probe: bool,
        confirm: bool,
    ) -> anyhow::Result<WattsBackendStatus> {
        let b = self.get_backend().await;
        let read = self.read_watts(b.as_ref(), probe).await?;
        // A read that does not ask the helper (watts off) only says it is installed. The protocol version it
        // answered with before is kept: rtss_helper() needs it, and without it the frame limit would report no
        // helper until RTSS_HELPER_RECHECK_MS passed. A helper removed or outdated since is 'not-installed' and
        // loses it.
        let watts = {
            let mut st = self.state.lock();
            let kept = st.watts.helper_version.filter(|_| {
                !probe
                    && read.state == WattsBackendStatusState::Ready
                    && read.helper_version.is_none()
                    && st.watts.state == WattsBackendStatusState::Ready
            });
            st.watts = match kept {
                Some(version) => WattsBackendStatus {
                    helper_version: Some(version),
                    ..read
                },
                None => read,
            };
            st.watts.clone()
        };
        let next = self.helper_state_of(b.as_ref(), &watts);
        let missed = {
            let mut st = self.state.lock();
            if st.helper == Some(PowerHelperState::Ready)
                && next == PowerHelperState::None
                && watts.state == WattsBackendStatusState::Error
                && !confirm
            {
                st.helper_misses += 1;
                Some(st.helper_misses)
            } else {
                None
            }
        };
        if let Some(misses) = missed {
            if misses < HELPER_LOSS_READS {
                if misses == 1 {
                    self.log.warn(format!(
                        "performance: the power helper did not answer ({})",
                        watts.message.as_deref().unwrap_or("no answer")
                    ));
                }
                self.sync_recheck();
                return Ok(watts);
            }
            self.log.warn(format!(
                "performance: the power helper did not answer {misses} times in a row"
            ));
        }
        {
            let mut st = self.state.lock();
            st.helper_misses = 0;
            st.helper = Some(next);
        }
        self.sync_recheck();
        Ok(watts)
    }

    /// The helper is asked again on its own while the choice in effect depends on it and it is not answering.
    fn sync_recheck(&self) {
        let backend = self.backend_now();
        let use_watts = self.perf().use_watts;
        let (wanted, running) = {
            let st = self.state.lock();
            let wanted = !st.disposed
                && match &backend {
                    None => false,
                    // Outside a session only watts still to be put back (a restore that failed) are worth asking
                    // for.
                    Some(_) if st.game_id.is_none() => st.watts_written,
                    Some(backend) => {
                        use_watts
                            && backend.method() != WattsMethod::AsusWmi
                            // Only a helper that may come back: a miss in progress, or one that is installed but
                            // not answering ('error'). A locked CPU or a PC without a method ('unsupported') never
                            // becomes ready on its own.
                            && (st.helper_misses > 0
                                || (st.chosen.is_some()
                                    && st.helper == Some(PowerHelperState::None)
                                    && st.watts.state == WattsBackendStatusState::Error))
                    }
                };
            (wanted, st.recheck_timer.is_some())
        };
        if !wanted {
            let timer = {
                let mut st = self.state.lock();
                st.recheck_every = 1;
                st.recheck_ticks = 0;
                st.recheck_timer.take()
            };
            if let Some(timer) = timer {
                (self.io().clear_interval)(timer);
            }
            return;
        }
        if running {
            return;
        }
        let me = self.me.clone();
        let timer = (self.io().set_interval)(
            Arc::new(move || {
                let Some(inner) = me.upgrade() else {
                    return;
                };
                // Backing off: a helper that keeps not answering is asked every 1, 2, 4 then 8 ticks (45 s up to
                // 6 min).
                {
                    let mut st = inner.state.lock();
                    st.recheck_ticks += 1;
                    if st.recheck_ticks % st.recheck_every.max(1) != 0 {
                        return;
                    }
                }
                let work = inner.clone();
                drop(inner.serial(async move {
                    if let Err(err) = work.recheck().await {
                        work.log.warn(format!(
                            "performance: asking the power helper again failed: {}",
                            error_text(&err)
                        ));
                    }
                }));
            }),
            HELPER_RECHECK_MS,
        );
        // dispose() runs beside the queue: a timer made while it cleared them must not stay behind.
        let unwanted = {
            let mut st = self.state.lock();
            if st.disposed {
                Some(timer)
            } else {
                st.recheck_timer.replace(timer)
            }
        };
        if let Some(timer) = unwanted {
            (self.io().clear_interval)(timer);
        }
    }

    async fn recheck(&self) -> anyhow::Result<()> {
        let (disposed, in_game, watts_written) = {
            let st = self.state.lock();
            (st.disposed, st.game_id.is_some(), st.watts_written)
        };
        if disposed {
            return Ok(());
        }
        if !in_game {
            // Outside sessions: only the watts a failed restore left are given back; nothing goes in effect.
            if !watts_written {
                self.sync_recheck();
                return Ok(());
            }
            match self.restore_watts().await {
                Ok(()) => {
                    self.log
                        .info("performance: the watts are back as Windows had them");
                    self.state.lock().error = None;
                    self.emit();
                }
                Err(err) => {
                    {
                        let mut st = self.state.lock();
                        st.recheck_every = (st.recheck_every * 2).min(HELPER_RECHECK_MAX_EVERY);
                        st.recheck_ticks = 0;
                    }
                    self.log.warn(format!(
                        "performance: putting the watts back failed again: {}",
                        error_text(&err)
                    ));
                }
            }
            self.sync_recheck();
            return Ok(());
        }
        let before = {
            let st = self.state.lock();
            (st.watts.clone(), st.helper)
        };
        self.refresh_watts(true, false).await?;
        let changed = {
            let mut st = self.state.lock();
            let changed = (st.watts.clone(), st.helper) != before;
            st.recheck_every = if changed || st.helper == Some(PowerHelperState::Ready) {
                1
            } else {
                (st.recheck_every * 2).min(HELPER_RECHECK_MAX_EVERY)
            };
            st.recheck_ticks = 0;
            changed
        };
        if self.re_effect().await?.is_none() && changed {
            self.emit();
        }
        self.sync_recheck();
        Ok(())
    }

    async fn read_watts(
        &self,
        b: Option<&Arc<dyn WattsBackend>>,
        probe: bool,
    ) -> anyhow::Result<WattsBackendStatus> {
        let Some(b) = b else {
            return Ok(WattsBackendStatus {
                message: Some(unsupported_message()),
                ..checking()
            });
        };
        if !probe {
            return b.status(Some(false)).await;
        }
        if b.method() != WattsMethod::AsusWmi {
            if let Err(err) = self.get_client().await {
                return Ok(WattsBackendStatus {
                    state: WattsBackendStatusState::Error,
                    method: Some(b.method().as_str().to_string()),
                    message: Some(error_text(&err)),
                    ..checking()
                });
            }
        }
        b.status(None).await
    }

    /// Watts were written (or a crash left them): remember it, on disk on the first one.
    async fn mark_watts(&self) {
        {
            let mut st = self.state.lock();
            if st.watts_written {
                return;
            }
            st.watts_written = true;
        }
        let written: std::io::Result<()> = async {
            tokio::fs::create_dir_all(self.deps.data_dir.join("performance")).await?;
            tokio::fs::write(&self.pending_file, "1").await
        }
        .await;
        if let Err(err) = written {
            self.log.warn(format!(
                "performance: could not note the watts to put back: {err}"
            ));
        }
    }

    async fn watts_restored(&self) {
        self.state.lock().watts_written = false;
        let _ = tokio::fs::remove_file(&self.pending_file).await;
    }

    /// Watts a crash left (or a restore that failed before PlayOut was closed) are to be put back.
    async fn has_pending_watts(&self) -> bool {
        tokio::fs::metadata(&self.pending_file).await.is_ok()
    }

    /// Give the watts back through the backend (connecting to the helper first); fails when that failed.
    async fn restore_watts(&self) -> anyhow::Result<()> {
        let Some(b) = self.get_backend().await else {
            self.watts_restored().await;
            return Ok(());
        };
        if b.method() != WattsMethod::AsusWmi {
            self.get_client().await?;
        }
        b.restore().await?;
        self.watts_restored().await;
        Ok(())
    }

    fn stop_timer(&self) {
        let timer = self.state.lock().timer.take();
        if let Some(timer) = timer {
            (self.io().clear_interval)(timer);
        }
    }

    fn start_timer(&self) {
        {
            let st = self.state.lock();
            if st.timer.is_some() || st.disposed {
                return;
            }
        }
        let me = self.me.clone();
        let timer = (self.io().set_interval)(
            Arc::new(move || {
                let Some(inner) = me.upgrade() else {
                    return;
                };
                let work = inner.clone();
                drop(inner.serial(async move { work.reapply_watts().await }));
            }),
            WATTS_REAPPLY_MS,
        );
        self.state.lock().timer = Some(timer);
    }

    async fn reapply_watts(&self) {
        let set = self.state.lock().watts_set;
        let (Some(set), Some(backend)) = (set, self.backend_now()) else {
            return;
        };
        match backend.set(set.watts, set.boost_watts).await {
            Ok(()) => self.mark_watts().await,
            Err(err) => self.log.warn(format!(
                "performance: re-applying watts failed: {}",
                error_text(&err)
            )),
        }
    }

    async fn watts_off(&self) -> Vec<String> {
        self.stop_timer();
        let written = {
            let mut st = self.state.lock();
            st.watts_set = None;
            st.watts_written
        };
        // Whatever cleared watts_set in between (a missed helper read, Dynamic TDP starting over), watts written are
        // put back: the helper's own restore runs only once PlayOut is gone, so nothing else would.
        if !written {
            return Vec::new();
        }
        match self.restore_watts().await {
            Ok(()) => Vec::new(),
            Err(err) => {
                self.log.warn(format!(
                    "performance: putting the watts back failed: {}",
                    error_text(&err)
                ));
                vec![t_main(
                    "mainPerformance.watts.restoreFailed",
                    Some(&translate_vars! { "error" => error_text(&err) }),
                )]
            }
        }
    }

    async fn apply_watts(&self, config: &PowerProfileConfig) -> anyhow::Result<Vec<String>> {
        let wanted =
            self.perf().use_watts && (config.watts.is_some() || config.boost_watts.is_some());
        if !wanted {
            return Ok(self.watts_off().await);
        }
        let status = self.refresh_watts(true, false).await?;
        let backend = self
            .backend_now()
            .filter(|_| status.state == WattsBackendStatusState::Ready);
        let Some(backend) = backend else {
            // Leave limits PlayOut set earlier (with a backend that has since failed) to the helper's own restore.
            self.stop_timer();
            self.state.lock().watts_set = None;
            return Ok(Vec::new());
        };
        let limits = resolve_limits(
            config.watts,
            config.boost_watts,
            &WattsRange {
                min: status.min_watts.unwrap_or(5.0),
                max: status.max_watts.unwrap_or(150.0),
            },
        );
        match backend.set(limits.watts, limits.boost_watts).await {
            Ok(()) => {
                self.state.lock().watts_set = Some(WattsSet {
                    watts: limits.watts,
                    boost_watts: limits.boost_watts,
                });
                self.mark_watts().await;
                self.start_timer();
                Ok(Vec::new())
            }
            Err(err) => Ok(vec![error_text(&err)]),
        }
    }

    // --- Dynamic TDP ------------------------------------------------------------------------------------------

    /// A choice as it applies on this PC now (the helper's state is read first when unknown). With a ready helper:
    /// 'auto', 'dynamic' and the fallback profiles are Dynamic TDP. Without: 'auto' is 'none', 'dynamic' is
    /// Balanced, the rest as they are. `None` is 'none'.
    async fn resolve(&self, choice: Choice) -> anyhow::Result<Option<PowerChoice>> {
        match choice {
            Choice::None => return Ok(None),
            Choice::Profile(PowerChoice::Custom) => return Ok(Some(PowerChoice::Custom)),
            _ => {}
        }
        let use_watts = self.perf().use_watts;
        let ready = {
            let mut st = self.state.lock();
            // Watts off: Dynamic TDP is not there, whatever was read before.
            if st.helper == Some(PowerHelperState::Ready) && !use_watts {
                st.helper = Some(PowerHelperState::None);
                st.helper_misses = 0;
            }
            st.helper == Some(PowerHelperState::Ready)
        };
        if !ready {
            self.refresh_watts(self.perf().use_watts, false).await?;
        }
        let (ready, first) = {
            let mut st = self.state.lock();
            let ready = st.helper == Some(PowerHelperState::Ready);
            let first = ready && is_fallback(choice) && st.logged_as_dynamic.insert(choice);
            (ready, first)
        };
        if ready {
            if first {
                self.log.info(format!(
                    "performance: {} is not offered with the power helper; using Dynamic TDP",
                    choice.as_str()
                ));
            }
            return Ok(Some(PowerChoice::Dynamic));
        }
        match choice {
            Choice::Auto | Choice::None => Ok(None),
            Choice::Profile(PowerChoice::Dynamic) => {
                self.log
                    .info("performance: Dynamic TDP needs the power helper; using Balanced");
                Ok(Some(PowerChoice::Balanced))
            }
            Choice::Profile(profile) => Ok(Some(profile)),
        }
    }

    async fn stop_dynamic(&self) {
        let (d, client) = {
            let mut st = self.state.lock();
            (st.dynamic.take(), st.client.clone())
        };
        let Some(d) = d else {
            return;
        };
        if let Some(timer) = d.timer {
            (self.io().clear_interval)(timer);
        }
        if d.measuring {
            if let Some(client) = client.filter(|c| c.supports(HelperClientFeature::Fps)) {
                let _ = client.fps_stop().await;
            }
        }
    }

    /// The game's pids to measure: its process tree (or name matches), else the spawned pid.
    async fn game_pids(&self) -> Vec<i64> {
        let list = self
            .deps
            .launcher
            .game_processes()
            .await
            .unwrap_or_default();
        let mut pids: Vec<i64> = list.iter().map(|p| i64::from(p.pid)).collect();
        let own = self
            .deps
            .launcher
            .running()
            .and_then(|running| running.pid)
            .map(i64::from);
        if let Some(own) = own {
            if own != 0 && !pids.contains(&own) {
                pids.push(own);
            }
        }
        pids.retain(|p| *p > 4);
        pids
    }

    /// Changes the Dynamic TDP run `id` while it is still the one running.
    fn with_dynamic<R>(&self, id: u64, change: impl FnOnce(&mut Dynamic) -> R) -> Option<R> {
        let mut st = self.state.lock();
        st.dynamic.as_mut().filter(|d| d.id == id).map(change)
    }

    /// (Re)start the helper's frame-rate measuring when the game's pids changed or it stopped. The pids are looked
    /// up again every FPS_PID_RESCAN_MS while no frames come (a launcher that hands over to the game) and every
    /// FPS_PID_REFRESH_MS while they do (a game that starts more processes).
    async fn ensure_fps(&self, id: u64, force: bool) {
        let client = self.state.lock().client.clone();
        let Some(client) = client.filter(|c| c.supports(HelperClientFeature::Fps)) else {
            return;
        };
        let t = self.now();
        let due = self.with_dynamic(id, |d| {
            let frames_lately = d.last_frame_at.is_some_and(|at| t - at < FPS_PID_RESCAN_MS);
            let every = if d.measuring && frames_lately {
                FPS_PID_REFRESH_MS
            } else {
                FPS_PID_RESCAN_MS
            };
            if !force && t - d.last_scan < every {
                return false;
            }
            d.last_scan = t;
            true
        });
        if due != Some(true) {
            return;
        }
        let pids = self.game_pids().await;
        let start = self.with_dynamic(id, |d| {
            if pids.is_empty() {
                d.measuring = false;
                return false;
            }
            let same_pids = pids.len() == d.pids.len() && pids.iter().all(|p| d.pids.contains(p));
            if d.measuring && same_pids {
                return false;
            }
            if !same_pids {
                // Other processes to measure: whatever made PresentMon stop may not apply to them.
                d.fps_fails = 0;
                d.fps_retry_at = 0;
            } else if t < d.fps_retry_at {
                return false;
            }
            d.pids = pids.clone();
            true
        });
        if start != Some(true) {
            return;
        }
        match client.fps_start(&pids).await {
            Ok(()) => {
                self.with_dynamic(id, |d| d.measuring = true);
            }
            Err(err) => {
                self.with_dynamic(id, |d| d.measuring = false);
                self.fps_failed(id, t, &format!("it did not start: {}", error_text(&err)));
            }
        }
    }

    /// PresentMon stopped or did not start for the same pids: wait longer before each restart, and log it once.
    fn fps_failed(&self, id: u64, t: i64, why: &str) {
        let failed = self.with_dynamic(id, |d| {
            d.fps_fails += 1;
            let step = (d.fps_fails as usize).min(FPS_RESTART_BACKOFF_MS.len()) - 1;
            let wait = FPS_RESTART_BACKOFF_MS[step];
            d.fps_retry_at = t + wait;
            (d.fps_fails, wait)
        });
        if let Some((1, wait)) = failed {
            self.log.warn(format!(
                "performance: measuring frames stopped ({why}); retrying in {} s, then less often",
                wait / 1000
            ));
        }
    }

    fn dynamic_config(&self, device: &WattsLimits) -> DynamicConfig {
        let p = self.perf();
        let limits = dynamic_limits(
            device,
            &DynamicUserLimits {
                min_watts: p.dynamic.min_watts,
                max_watts: p.dynamic.max_watts,
            },
        );
        let mut config = DYNAMIC_DEFAULTS.config(self.target_fps() as f64, limits, device.max);
        config.min_write_ms = match self.backend_now() {
            Some(backend) if backend.method() == WattsMethod::AsusWmi => ASUS_MIN_WRITE_MS,
            _ => 0,
        };
        config
    }

    /// One second of Dynamic TDP: read the frame rate, step the controller, write what changed, emit the readout.
    async fn dynamic_tick(&self) {
        let (id, device) = {
            let st = self.state.lock();
            if st.disposed {
                return;
            }
            match st.dynamic.as_ref() {
                Some(d) => (d.id, d.device),
                None => return,
            }
        };
        let Some(backend) = self.backend_now() else {
            return;
        };
        let mut fps: Option<f64> = None;
        let mut frame_time_ms: Option<f64> = None;
        self.ensure_fps(id, false).await;
        let measuring = self.with_dynamic(id, |d| d.measuring) == Some(true);
        let client = self
            .state
            .lock()
            .client
            .clone()
            .filter(|c| measuring && c.supports(HelperClientFeature::Fps));
        let reading = match client {
            Some(client) => Some(client.fps().await),
            None => None,
        };
        match reading {
            Some(Err(err)) => {
                let first = self.with_dynamic(id, |d| {
                    let first = d.failures == 0;
                    d.failures += 1;
                    d.measuring = false;
                    first
                });
                if first == Some(true) {
                    self.log.warn(format!(
                        "performance: reading the frame rate failed: {}",
                        error_text(&err)
                    ));
                }
            }
            Some(Ok(r)) => {
                fps = r.fps;
                frame_time_ms = r.frame_time_ms;
                let now = self.now();
                if fps.is_some() {
                    self.with_dynamic(id, |d| {
                        d.last_frame_at = Some(now);
                        d.fps_fails = 0;
                        d.fps_retry_at = 0;
                    });
                }
                // PresentMon stopped: every measured process exited (a launcher handed over to the game; the pids
                // looked up again differ, so it starts at once) or PresentMon itself exited (the same pids:
                // restarted after a wait).
                if !r.running {
                    if fps.is_none() {
                        self.fps_failed(id, now, "PresentMon is not running");
                    }
                    self.with_dynamic(id, |d| {
                        d.measuring = false;
                        d.last_scan = 0;
                    });
                }
                self.with_dynamic(id, |d| d.failures = 0);
            }
            None => {
                self.with_dynamic(id, |d| d.failures = 0);
            }
        }
        let Some(prev) = self.with_dynamic(id, |d| d.state.clone()) else {
            return;
        };
        let step = dynamic_step(&prev, fps, self.now(), &self.dynamic_config(&device));
        let state = step.state;
        self.with_dynamic(id, |d| d.state = state.clone());
        if let Some(write) = step.write {
            match backend
                .set(Some(write.watts), Some(write.boost_watts))
                .await
            {
                Ok(()) => {
                    self.state.lock().watts_set = Some(WattsSet {
                        watts: Some(write.watts),
                        boost_watts: Some(write.boost_watts),
                    });
                    self.mark_watts().await;
                }
                Err(err) => {
                    self.log.warn(format!(
                        "performance: Dynamic TDP could not set {} W: {}",
                        write.watts,
                        error_text(&err)
                    ));
                    // Not in force: the next tick writes it again.
                    self.with_dynamic(id, |d| d.state.written = false);
                }
            }
        }
        let status = DynamicTdpStatus {
            target_fps: self.target_fps(),
            state: state.phase,
            fps: state.ema.map(|ema| js_round(ema * 10.0) / 10.0),
            frame_time_ms: if fps.is_some() { frame_time_ms } else { None },
            watts: if state.written {
                Some(state.watts)
            } else {
                None
            },
        };
        // The readout: at most one event a tick, and only when it changed (fps rounded to whole frames).
        let key = format!(
            "{}|{}|{:?}|{:?}",
            status.target_fps,
            status.state.as_str(),
            status.fps.map(js_round),
            status.watts
        );
        let changed = self.with_dynamic(id, |d| {
            d.status = status;
            if key != d.last_emitted {
                d.last_emitted = key;
                true
            } else {
                false
            }
        });
        if changed == Some(true) {
            self.emit();
        }
    }

    /// Dynamic TDP during a game: start the controller (from the middle of the range) and its 1 s tick.
    async fn start_dynamic(&self) -> anyhow::Result<Vec<String>> {
        self.stop_dynamic().await;
        // The no-driver part goes neutral only for the game (profiles.rs saves what was there; it comes back after
        // it). First, so an earlier profile's CPU cap and power mode (Silent by hand) are not left in force when
        // Dynamic TDP cannot start below.
        let mut problems = self.profiles().apply(&DYNAMIC_NEUTRAL).await;
        let needs_helper = || t_main("mainPerformance.dynamic.needsHelper", None);
        if !self.perf().use_watts {
            {
                let mut st = self.state.lock();
                st.helper = Some(PowerHelperState::None);
                st.helper_misses = 0;
            }
            problems.extend(self.watts_off().await);
            problems.push(needs_helper());
            return Ok(problems);
        }
        let status = self.refresh_watts(true, false).await?;
        let helper = self.state.lock().helper;
        if status.state != WattsBackendStatusState::Ready
            || self.backend_now().is_none()
            || helper != Some(PowerHelperState::Ready)
        {
            // Nothing of an earlier profile (Custom watts) is written again: the helper's own restore covers the
            // rest.
            self.stop_timer();
            self.state.lock().watts_set = None;
            problems.push(needs_helper());
            return Ok(problems);
        }
        // Until the controller's first write lands, the 30 s re-apply has nothing of an earlier profile to put back.
        self.state.lock().watts_set = None;
        let device = WattsLimits {
            min: status.min_watts.unwrap_or(5.0),
            max: status.max_watts.unwrap_or(150.0),
        };
        let p = self.perf();
        let target = self.target_fps();
        let limits = dynamic_limits(
            &device,
            &DynamicUserLimits {
                min_watts: p.dynamic.min_watts,
                max_watts: p.dynamic.max_watts,
            },
        );
        let state = create_dynamic_state(&limits, target as f64, self.now(), None);
        let id = {
            let mut st = self.state.lock();
            let id = st.next_dynamic_id;
            st.next_dynamic_id += 1;
            st.dynamic = Some(Dynamic {
                id,
                state,
                device,
                timer: None,
                pids: Vec::new(),
                measuring: false,
                last_scan: 0,
                last_frame_at: None,
                status: DynamicTdpStatus {
                    target_fps: target,
                    state: DynamicTdpStatusState::Measuring,
                    fps: None,
                    frame_time_ms: None,
                    watts: None,
                },
                last_emitted: String::new(),
                failures: 0,
                fps_fails: 0,
                fps_retry_at: 0,
            });
            id
        };
        let me = self.me.clone();
        let timer = (self.io().set_interval)(
            Arc::new(move || {
                let Some(inner) = me.upgrade() else {
                    return;
                };
                let work = inner.clone();
                drop(inner.serial(async move { work.dynamic_tick().await }));
            }),
            DYNAMIC_TICK_MS as u64,
        );
        self.with_dynamic(id, |d| d.timer = Some(timer));
        self.ensure_fps(id, true).await;
        self.dynamic_tick().await;
        self.start_timer();
        Ok(problems)
    }

    /// A saved choice as it is now: the default (or the running game's own) is read again; the rest as they are.
    fn saved_choice(&self, c: &Chosen) -> Choice {
        if c.why != Some(PerformanceStatusSource::Default) {
            return c.choice;
        }
        self.default_choice(self.perf().default_profile)
    }

    /// The running game's own profile, else `default_profile`.
    fn default_choice(&self, default_profile: PerformanceSettingsDefaultProfile) -> Choice {
        let game_id = self.state.lock().game_id.clone();
        let own = game_id.and_then(|id| self.game_profile_of(&id));
        match own {
            Some(own) => Choice::Profile(own),
            None => Choice::from(default_profile),
        }
    }

    /// The helper's readiness changed since the choice in effect went on (it compiles its C# for a while after
    /// boot, was installed, removed, crashed or is outdated): the choice goes in effect again as it applies now
    /// (Dynamic TDP for 'auto', 'dynamic' and the fallback profiles with the helper; without, 'auto' as 'none',
    /// 'dynamic' as Balanced, a fallback profile as itself). Also when Dynamic TDP is in effect in a game without
    /// its controller (it found the helper not answering when it went on, before that counted as gone). None when
    /// nothing changed.
    async fn re_effect(&self) -> anyhow::Result<Option<PerformanceStatus>> {
        let chosen = {
            let st = self.state.lock();
            // Outside sessions nothing is in effect, whatever the helper does.
            let Some(chosen) = st.chosen.filter(|_| st.game_id.is_some()) else {
                return Ok(None);
            };
            let ready = st.helper == Some(PowerHelperState::Ready);
            let stalled = st.active == Some(PowerChoice::Dynamic)
                && st.dynamic.is_none()
                && ready
                && st.watts.state == WattsBackendStatusState::Ready;
            if ready == chosen.ready && !stalled {
                return Ok(None);
            }
            chosen
        };
        let choice = self.saved_choice(&chosen);
        Ok(Some(self.effect(choice, chosen.why).await?))
    }

    /// Put a profile (or Windows' own settings) in effect; answers with the status emitted.
    async fn effect(&self, choice: Choice, why: Source) -> anyhow::Result<PerformanceStatus> {
        // PORT-NOTE: TS called itself once more (`retry` false) when the helper's readiness changed underneath; a
        // loop here, which is the same two passes at most.
        let (mut choice, mut why, mut retry) = (choice, why, true);
        loop {
            let mut problems: Vec<String> = Vec::new();
            self.stop_dynamic().await;
            let profile = self.resolve(choice).await?;
            let in_game = {
                let mut st = self.state.lock();
                // What this choice does depends on the helper: re_effect puts it in effect again when its readiness
                // changes.
                st.chosen =
                    if matches!(choice, Choice::Auto | Choice::Profile(PowerChoice::Dynamic))
                        || is_fallback(choice)
                    {
                        Some(Chosen {
                            choice,
                            why,
                            ready: st.helper == Some(PowerHelperState::Ready),
                        })
                    } else {
                        None
                    };
                st.manual_none =
                    choice == Choice::None && why == Some(PerformanceStatusSource::Manual);
                st.game_id.is_some()
            };
            match profile.map(|profile| (profile, profile.profile_id())) {
                None => {
                    problems.extend(self.profiles().restore().await);
                    problems.extend(self.watts_off().await);
                    let mut st = self.state.lock();
                    st.active = None;
                    st.source = None;
                }
                Some((profile, Some(id))) => {
                    let config = profile_config(&self.perf(), id);
                    problems.extend(self.profiles().apply(&config).await);
                    problems.extend(self.apply_watts(&config).await?);
                    let mut st = self.state.lock();
                    st.active = Some(profile);
                    st.source = why;
                }
                Some((profile, None)) => {
                    // Set first: the controller's target depends on why Dynamic TDP is on (the game's own target or
                    // not).
                    {
                        let mut st = self.state.lock();
                        st.active = Some(profile);
                        st.source = why;
                    }
                    if in_game {
                        problems.extend(self.start_dynamic().await?);
                    } else {
                        // Outside games Windows keeps its own settings, as with 'none' (what a session changed is
                        // put back); in a game start_dynamic makes the no-driver part neutral and the controller
                        // takes the watts over.
                        problems.extend(self.profiles().restore().await);
                        problems.extend(self.watts_off().await);
                    }
                }
            }
            // The helper's readiness changed while this went on (watts read for the profile, Dynamic TDP that found
            // no helper): once more, as the choice applies now.
            let again = {
                let st = self.state.lock();
                st.chosen
                    .filter(|c| retry && (st.helper == Some(PowerHelperState::Ready)) != c.ready)
            };
            if let Some(chosen) = again {
                choice = self.saved_choice(&chosen);
                why = chosen.why;
                retry = false;
                continue;
            }
            let error = if problems.is_empty() {
                None
            } else {
                Some(problems.join(" "))
            };
            self.state.lock().error = error.clone();
            let name = profile.map(|profile| profile.as_str()).unwrap_or("none");
            match error {
                Some(error) => self.log.warn(format!("performance: {name}: {error}")),
                None => self.log.info(format!(
                    "performance: {name} ({})",
                    why.map(|why| why.as_str()).unwrap_or("none")
                )),
            }
            return Ok(self.emit());
        }
    }

    fn game_profile_of(&self, id: &str) -> Option<PowerChoice> {
        if !self.perf().per_game {
            return None;
        }
        self.deps
            .library
            .get_game(id)
            .and_then(|game| game.user.performance)
            .map(|performance| performance.profile)
    }

    fn on_session_started(
        &self,
        id: String,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.arc();
        self.serial_try(async move {
            {
                let mut st = inner.state.lock();
                // A new session (or one replacing another): an overlay pick of the earlier game does not carry over.
                if st.game_id.as_deref() != Some(id.as_str()) {
                    st.manual_target = None;
                }
                st.game_id = Some(id.clone());
            }
            match inner.game_profile_of(&id) {
                Some(own) => {
                    inner
                        .effect(Choice::Profile(own), Some(PerformanceStatusSource::Game))
                        .await
                }
                None => {
                    let default = Choice::from(inner.perf().default_profile);
                    inner
                        .effect(default, Some(PerformanceStatusSource::Default))
                        .await
                }
            }
        })
    }

    fn on_session_ended(
        &self,
        id: String,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.arc();
        self.serial_try(async move {
            let ours = {
                let mut st = inner.state.lock();
                if st.game_id.as_deref() == Some(id.as_str()) {
                    st.game_id = None;
                    // A pick in the overlay lasted for that game only: Windows' own settings and watts come back.
                    st.manual_target = None;
                    true
                } else {
                    false
                }
            };
            if !ours {
                return Ok(inner.snapshot());
            }
            inner.effect(Choice::None, None).await
        })
    }

    /// At start with no session: a profile a crash (or a kill) left on during a game is taken off, its watts too
    /// (the helper's state of its own first change says what to put back; nothing when it has none). Nothing else
    /// is asked of the helper, and nothing is put in effect.
    async fn clean_up_leftovers(&self) -> anyhow::Result<PerformanceStatus> {
        let before = self.profiles().has_before().await;
        let pending = self.has_pending_watts().await;
        if !before && !pending {
            return Ok(self.snapshot());
        }
        self.log
            .info("performance: the last run left a profile or watts on; putting Windows back");
        match self.get_backend().await {
            Some(b) => {
                // Watts are only there to put back with an installed helper (or ASUS firmware watts).
                let installed = if b.method() == WattsMethod::AsusWmi {
                    Ok(true)
                } else {
                    b.status(Some(false))
                        .await
                        .map(|status| status.state == WattsBackendStatusState::Ready)
                };
                match installed {
                    Ok(true) => self.mark_watts().await,
                    Ok(false) => {
                        if pending {
                            self.watts_restored().await;
                        }
                    }
                    Err(err) => {
                        self.log.warn(format!(
                            "performance: reading the power helper failed: {}",
                            error_text(&err)
                        ));
                        if pending {
                            self.mark_watts().await;
                        }
                    }
                }
            }
            None => {
                if pending {
                    self.watts_restored().await;
                }
            }
        }
        // 'none' gives the watts back (watts_off); a restore that fails stays noted and is retried (recheck).
        self.effect(Choice::None, None).await
    }

    fn on_settings(&self) {
        let p = self.perf();
        let key = json_key(&p);
        let previous = {
            let mut st = self.state.lock();
            if key == st.last_perf {
                return;
            }
            let previous = if st.last_perf.is_empty() {
                None
            } else {
                st.last_perf_settings.take()
            };
            st.last_perf = key;
            st.last_perf_settings = Some(p.clone());
            previous
        };
        let Some(previous) = previous else {
            return;
        };
        let inner = self.arc();
        drop(self.serial(async move {
            if let Err(err) = inner.settings_changed(&previous, &p).await {
                inner.log.warn(format!(
                    "performance: settings change: {}",
                    error_text(&err)
                ));
            }
        }));
    }

    async fn settings_changed(
        &self,
        previous: &PerformanceSettings,
        p: &PerformanceSettings,
    ) -> anyhow::Result<()> {
        let in_game = {
            let mut st = self.state.lock();
            if previous.dynamic.target_fps != p.dynamic.target_fps {
                st.manual_target = None;
            }
            st.game_id.is_some()
        };
        if !in_game {
            // Outside sessions nothing goes in effect: a changed default or profile applies at the next game. Watts
            // on or off only changes what Settings shows about the helper.
            if previous.use_watts != p.use_watts {
                self.refresh_watts(p.use_watts, false).await?;
            }
            self.emit();
            return Ok(());
        }
        if previous.use_watts != p.use_watts {
            // Watts on or off: the helper is ready or not now (read first, so nothing stale is used).
            self.refresh_watts(p.use_watts, false).await?;
            let (manual_none, source, chosen, active) = {
                let st = self.state.lock();
                (st.manual_none, st.source, st.chosen, st.active)
            };
            if !manual_none {
                // That changes what 'auto', 'dynamic' and the fallback profiles do: put the choice in effect again
                // (the default when it is what is in effect, else the choice as saved; Windows' own by hand stays
                // as it is).
                if source == Some(PerformanceStatusSource::Default) || source.is_none() {
                    self.effect(
                        self.default_choice(p.default_profile),
                        Some(source.unwrap_or(PerformanceStatusSource::Default)),
                    )
                    .await?;
                    return Ok(());
                }
                if let Some(chosen) = chosen {
                    self.effect(self.saved_choice(&chosen), chosen.why).await?;
                    return Ok(());
                }
                if let Some(active) = active {
                    self.effect(Choice::Profile(active), source).await?;
                    return Ok(());
                }
            }
        }
        let (active, source) = {
            let st = self.state.lock();
            (st.active, st.source)
        };
        // The profile in effect changed (Settings, or the overlay's CPU boost tile: its own or a preset's
        // override).
        if let Some((active, id)) = active.and_then(|a| a.profile_id().map(|id| (a, id))) {
            if json_key(&profile_config(previous, id)) != json_key(&profile_config(p, id)) {
                self.effect(Choice::Profile(active), source).await?;
                return Ok(());
            }
        }
        // Dynamic TDP reads its target, floor and ceiling every tick.
        if active == Some(PowerChoice::Dynamic) {
            let target = self.target_fps();
            if let Some(d) = self.state.lock().dynamic.as_mut() {
                d.status.target_fps = target;
            }
        }
        self.emit();
        Ok(())
    }

    /// The helper's client when it is installed, answering and at protocol `version` or later; None otherwise. A
    /// helper that is not ready is asked again at most every RTSS_HELPER_RECHECK_MS.
    async fn ready_client(&self, version: i64) -> Option<Arc<dyn HelperClient>> {
        if self.state.lock().disposed {
            return None;
        }
        let b = self.get_backend().await?;
        if b.method() == WattsMethod::AsusWmi {
            return None;
        }
        let is_ready = || {
            let st = self.state.lock();
            st.watts.state == WattsBackendStatusState::Ready
                && st.watts.helper_version.unwrap_or(0) >= version
        };
        // Not answering (or not read with its version yet): ask the helper again, but not on every overlay refresh.
        if !is_ready() {
            let now = self.now();
            let due = {
                let mut st = self.state.lock();
                let due = st
                    .rtss_checked_at
                    .map_or(true, |at| now - at >= RTSS_HELPER_RECHECK_MS);
                if due {
                    st.rtss_checked_at = Some(now);
                }
                due
            };
            if due {
                let inner = self.arc();
                let read = self
                    .serial_try(async move {
                        inner.refresh_watts(true, false).await?;
                        inner.re_effect().await?;
                        Ok(())
                    })
                    .await;
                if let Err(err) = read {
                    self.log.warn(format!(
                        "performance: reading the power helper failed: {}",
                        error_text(&err)
                    ));
                }
            }
        }
        if is_ready() {
            self.state.lock().client.clone()
        } else {
            None
        }
    }

    fn start(&self) {
        {
            let st = self.state.lock();
            if !st.unsubs.is_empty() || st.disposed {
                return;
            }
        }
        let p = self.perf();
        {
            let mut st = self.state.lock();
            st.last_perf = json_key(&p);
            st.last_perf_settings = Some(p);
        }
        let started = {
            let me = self.me.clone();
            self.deps
                .events
                .on(PlayOutEventName::SessionStarted, move |event| {
                    if let (PlayOutEvent::SessionStarted(e), Some(inner)) = (event, me.upgrade()) {
                        inner.background(inner.on_session_started(e.game_id.clone()));
                    }
                })
        };
        let ended = {
            let me = self.me.clone();
            self.deps
                .events
                .on(PlayOutEventName::SessionEnded, move |event| {
                    if let (PlayOutEvent::SessionEnded(e), Some(inner)) = (event, me.upgrade()) {
                        inner.background(inner.on_session_ended(e.game_id.clone()));
                    }
                })
        };
        let changed = {
            let me = self.me.clone();
            self.deps.settings.on_change(Arc::new(move |_: &Settings| {
                if let Some(inner) = me.upgrade() {
                    inner.on_settings();
                }
            }))
        };
        self.state.lock().unsubs = vec![started, ended, changed];
        if let Some(running) = self.deps.launcher.running() {
            // A game PlayOut launched already runs: its session's profile goes on (the helper is asked then).
            self.background(self.on_session_started(running.game_id));
            return;
        }
        // No session: Windows keeps its own settings. Only what a crash left on is put back; the default profile is
        // not applied and the helper is not started or asked: Settings reads whether it is installed.
        let inner = self.arc();
        self.background(async move {
            inner.clean_up_leftovers().await?;
            inner.refresh_watts(false, false).await?;
            Ok(inner.emit())
        });
    }

    async fn apply(
        &self,
        profile: ApplyPowerProfileChoice,
        for_game: Option<Option<String>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> anyhow::Result<PerformanceStatus> {
        let choice = Choice::from(profile);
        let (running, helper) = {
            let st = self.state.lock();
            (st.game_id.clone(), st.helper)
        };
        let wanted = options
            .and_then(|options| options.target_fps)
            .map(|fps| clamp_fps(f64::from(fps)));
        // api.rs: a game id keeps the profile as that game's own ('none' clears it); null clears the running game's.
        match &for_game {
            Some(for_game) => {
                // TS `if (target)`: an empty id names no game.
                let target = for_game
                    .clone()
                    .or_else(|| running.clone())
                    .filter(|id| !id.is_empty());
                let keep = for_game.is_some() && choice != Choice::None;
                // With the helper a fallback profile is kept as Dynamic TDP (what it runs as).
                let saved = match choice {
                    Choice::Profile(_)
                        if helper == Some(PowerHelperState::Ready) && is_fallback(choice) =>
                    {
                        Some(PowerChoice::Dynamic)
                    }
                    Choice::Profile(profile) => Some(profile),
                    Choice::None | Choice::Auto => None,
                };
                if let Some(target) = target {
                    // Dynamic TDP keeps the game's own target (a new one, or the one it had).
                    let (had, unknown) = match self
                        .deps
                        .library
                        .get_game(&target)
                        .and_then(|game| game.user.performance)
                    {
                        Some(before) => (before.target_fps, before.unknown),
                        None => (None, Default::default()),
                    };
                    let target_fps = if saved == Some(PowerChoice::Dynamic) {
                        wanted.or(had)
                    } else {
                        None
                    };
                    let performance =
                        saved
                            .filter(|_| keep)
                            .map(|profile| GameUserDataPerformance {
                                profile,
                                target_fps,
                                unknown,
                            });
                    self.deps.library.update_game(
                        &target,
                        GameUserPatch {
                            user: Some(GameUserDataPatch {
                                performance: Some(performance),
                                ..GameUserDataPatch::default()
                            }),
                            ..GameUserPatch::default()
                        },
                    )?;
                }
            }
            None => {
                if choice == Choice::Profile(PowerChoice::Dynamic) && running.is_some() {
                    if let Some(wanted) = wanted {
                        self.state.lock().manual_target = Some(wanted);
                    }
                }
            }
        }
        // Outside sessions a choice is only saved (for its game): nothing goes in effect until a game runs.
        if running.is_none() {
            return Ok(self.emit());
        }
        let own_for_running =
            for_game.as_ref().is_some_and(|g| *g == running) && choice != Choice::None;
        let why = Some(if own_for_running {
            PerformanceStatusSource::Game
        } else {
            PerformanceStatusSource::Manual
        });
        // Only the target changed: the controller keeps running and picks it up on its next tick.
        if choice == Choice::Profile(PowerChoice::Dynamic) {
            let running_dynamic = {
                let mut st = self.state.lock();
                if st.active == Some(PowerChoice::Dynamic) && st.dynamic.is_some() {
                    st.source = why;
                    st.chosen = Some(Chosen {
                        choice,
                        why,
                        ready: st.helper == Some(PowerHelperState::Ready),
                    });
                    true
                } else {
                    false
                }
            };
            if running_dynamic {
                let target = self.target_fps();
                if let Some(d) = self.state.lock().dynamic.as_mut() {
                    d.status.target_fps = target;
                }
                return Ok(self.emit());
            }
        }
        self.effect(choice, why).await
    }

    async fn install_helper(&self) -> anyhow::Result<PerformanceStatus> {
        let b = match self.get_backend().await {
            Some(b) if b.method() != WattsMethod::AsusWmi => b,
            other => {
                self.state.lock().error = Some(match other {
                    Some(_) => t_main("mainPerformance.watts.noHelperNeeded", None),
                    None => unsupported_message(),
                });
                return Ok(self.emit());
            }
        };
        let Some(module) = b.module() else {
            return Err(anyhow!(
                "the {} watts method names no helper module",
                b.method()
            ));
        };
        let sid = self.get_sid().await?;
        let result = (self.io().install)(module, sid).await?;
        let failed = install_error(&result);
        let ok = failed.is_none();
        self.state.lock().error = failed;
        if ok {
            // The install started the task; the helper compiles its C# before its pipe is there.
            let waited = match self.get_client().await {
                Ok(client) if client.supports(HelperClientFeature::WaitUntilRunning) => {
                    client.wait_until_running(HELPER_START_MS).await
                }
                Ok(_) => Ok(()),
                Err(err) => Err(err),
            };
            if let Err(err) = waited {
                self.log.warn(format!(
                    "performance: the power helper did not start: {}",
                    error_text(&err)
                ));
                // Installed, but not serving: say so (a reinstall would not help), with what went wrong.
                self.state.lock().error = Some(t_main(
                    "mainPerformance.helper.didNotStart",
                    Some(&translate_vars! { "error" => error_text(&err) }),
                ));
            }
        }
        self.refresh_watts(true, false).await?;
        let (ready, game_id, active, source) = {
            let st = self.state.lock();
            (
                st.helper == Some(PowerHelperState::Ready),
                st.game_id.clone(),
                st.active,
                st.source,
            )
        };
        if ok && ready {
            // What waited for the helper ('auto', 'dynamic' or a fallback profile, as Dynamic TDP) goes on now.
            if let Some(done) = self.re_effect().await? {
                return Ok(done);
            }
        }
        if let Some(game_id) = game_id.as_deref() {
            if ok
                && ready
                && (active == Some(PowerChoice::Dynamic)
                    || source != Some(PerformanceStatusSource::Manual))
            {
                // Dynamic TDP (or the 'auto' default) can start now.
                let own = self.game_profile_of(game_id);
                if active == Some(PowerChoice::Dynamic) {
                    return self
                        .effect(Choice::Profile(PowerChoice::Dynamic), source)
                        .await;
                }
                if own.is_none()
                    && self.perf().default_profile == PerformanceSettingsDefaultProfile::Auto
                {
                    return self
                        .effect(Choice::Auto, Some(PerformanceStatusSource::Default))
                        .await;
                }
            }
            if ok {
                if let Some(id) = active.and_then(|active| active.profile_id()) {
                    let problems = self.apply_watts(&profile_config(&self.perf(), id)).await?;
                    if !problems.is_empty() {
                        self.state.lock().error = Some(problems.join(" "));
                    }
                }
            }
        }
        Ok(self.emit())
    }

    async fn remove_helper(&self) -> anyhow::Result<PerformanceStatus> {
        let b = self.get_backend().await;
        if b.is_some_and(|b| b.method() != WattsMethod::AsusWmi) {
            self.stop_dynamic().await;
            let problems = self.watts_off().await;
            let client = self.state.lock().client.take();
            if let Some(client) = client {
                client.close();
            }
            let result = (self.io().remove)().await?;
            match install_error(&result) {
                None => {
                    let written = {
                        let mut st = self.state.lock();
                        st.error = Some(problems.join(" ")).filter(|error| !error.is_empty());
                        st.watts_written
                    };
                    // Without the helper nothing can put them back any more (a restart does): nothing is retried.
                    if written {
                        self.watts_restored().await;
                    }
                }
                Some(message) => self.state.lock().error = Some(message),
            }
        }
        let removing = self.state.lock().error.clone();
        self.refresh_watts(true, true).await?;
        // A choice that ran as Dynamic TDP goes back to what it is without the helper.
        if self.re_effect().await?.is_some() {
            let mut st = self.state.lock();
            let both = [removing, st.error.clone()]
                .into_iter()
                .flatten()
                .filter(|error| !error.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            st.error = Some(both).filter(|error| !error.is_empty());
        }
        Ok(self.emit())
    }

    fn memory_tier(&self) -> MemorySystemTier {
        // Not looked at yet (early in the start): nothing is claimed about this PC.
        let Some(backend) = self.backend.get() else {
            return MemorySystemTier::Unknown;
        };
        match backend {
            Some(backend) if backend.method() != WattsMethod::AsusWmi => {}
            _ => return MemorySystemTier::Unavailable,
        }
        let watts = self.state.lock().watts.clone();
        match watts.state {
            // Installed and not asked yet (no version read): its helper.ps1 is this version's, so it has the
            // operation.
            WattsBackendStatusState::Ready => {
                if watts.helper_version.unwrap_or(HELPER_MEMORY_VERSION) >= HELPER_MEMORY_VERSION {
                    MemorySystemTier::Ready
                } else {
                    MemorySystemTier::Outdated
                }
            }
            WattsBackendStatusState::NotInstalled => {
                if is_helper_outdated_message(watts.message.as_deref()) {
                    MemorySystemTier::Outdated
                } else {
                    MemorySystemTier::Missing
                }
            }
            // Installed but not answering: the row offers Remove only, then Install.
            WattsBackendStatusState::Error => MemorySystemTier::NotAnswering,
            WattsBackendStatusState::Unsupported => MemorySystemTier::Unavailable,
        }
    }

    async fn dispose(&self) {
        let unsubs = {
            let mut st = self.state.lock();
            if st.disposed {
                return;
            }
            st.disposed = true;
            std::mem::take(&mut st.unsubs)
        };
        for unsubscribe in unsubs {
            unsubscribe();
        }
        self.stop_timer();
        self.sync_recheck();
        let inner = self.arc();
        let done = self
            .serial(async move {
                inner.stop_dynamic().await;
                // A restore that fails stays noted on disk (the next start retries it); the helper also restores on
                // its own once PlayOut is gone.
                inner.watts_off().await;
                let problems = inner.profiles().restore().await;
                if !problems.is_empty() {
                    inner.log.warn(format!(
                        "performance: restoring on exit: {}",
                        problems.join(" ")
                    ));
                }
            })
            .await;
        if let Err(err) = done {
            self.log.warn(error_text(&err));
        }
        let client = self.state.lock().client.take();
        if let Some(client) = client {
            client.close();
        }
        if let Some(dispose) = self.io.get().and_then(|io| io.dispose.clone()) {
            dispose();
        }
    }
}

/// The helper's RivaTuner operations, through its client.
struct ClientRtssHelper(Arc<dyn HelperClient>);

#[async_trait]
impl RtssHelper for ClientRtssHelper {
    async fn rtss_limit(&self, exe: &str, fps: i64) -> anyhow::Result<RtssLimitResult> {
        self.0.rtss_limit(exe, fps).await
    }

    async fn rtss_self(&self, exe: &str) -> anyhow::Result<RtssSelfResult> {
        self.0.rtss_self(exe).await
    }

    async fn rtss_restore(&self) -> anyhow::Result<RtssRestoreResult> {
        self.0.rtss_restore().await
    }
}

/// The helper's memory cleanup, through its client.
struct ClientMemoryHelper(Arc<dyn HelperClient>);

#[async_trait]
impl MemoryHelper for ClientMemoryHelper {
    async fn memory_trim(
        &self,
        pids: &[i64],
        options: &MemoryTrimOptions,
        timeout_ms: Option<u64>,
    ) -> anyhow::Result<HelperMemoryResult> {
        self.0.memory_trim(pids, options, timeout_ms).await
    }
}

impl PerformanceService {
    pub fn start(&self) {
        self.inner.start();
    }

    pub fn status(&self) -> PerformanceStatus {
        self.inner.snapshot()
    }

    /// Re-reads the watts backend (the helper's current watts) and emits.
    pub fn refresh(
        &self,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.inner.clone();
        self.inner.serial_try(async move {
            inner.refresh_watts(true, false).await?;
            match inner.re_effect().await? {
                Some(status) => Ok(status),
                None => Ok(inner.emit()),
            }
        })
    }

    /// `for_game`: `None` not given; `Some(Some(id))` keeps the profile as that game's own ('none' clears it);
    /// `Some(None)` clears the running game's.
    pub fn apply(
        &self,
        profile: impl Into<ApplyPowerProfileChoice>,
        for_game: Option<Option<&str>>,
        options: Option<ApplyPowerProfileOptions>,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.inner.clone();
        let profile = profile.into();
        let for_game = for_game.map(|id| id.map(str::to_string));
        self.inner
            .serial_try(async move { inner.apply(profile, for_game, options).await })
    }

    pub fn install_helper(
        &self,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.inner.clone();
        self.inner
            .serial_try(async move { inner.install_helper().await })
    }

    pub fn remove_helper(
        &self,
    ) -> impl Future<Output = anyhow::Result<PerformanceStatus>> + Send + 'static {
        let inner = self.inner.clone();
        self.inner
            .serial_try(async move { inner.remove_helper().await })
    }

    /// After the PC wakes: write the watts again.
    pub fn resume(&self) -> impl Future<Output = anyhow::Result<()>> + Send + 'static {
        let inner = self.inner.clone();
        // Only a session's watts are written again (outside one PlayOut has none set).
        self.inner.serial(async move {
            if inner.state.lock().game_id.is_some() {
                inner.reapply_watts().await;
            }
        })
    }

    /// Stops the timers and puts Windows back as it was before PlayOut changed it.
    pub async fn dispose(&self) {
        self.inner.dispose().await;
    }

    /// The power helper's RivaTuner operations (per-game frame limits) when it is installed, answering and at
    /// protocol HELPER_RTSS_VERSION or later; None otherwise (not on this PC, not installed, outdated or not
    /// answering). A helper that is not ready is asked again at most every RTSS_HELPER_RECHECK_MS.
    pub async fn rtss_helper(&self) -> Option<Arc<dyn RtssHelper>> {
        let client = self.inner.ready_client(HELPER_RTSS_VERSION).await?;
        if !client.supports(HelperClientFeature::Rtss) {
            return None;
        }
        Some(Arc::new(ClientRtssHelper(client)))
    }

    /// The power helper's system-wide memory cleanup, under the same conditions as rtss_helper() but from protocol
    /// HELPER_MEMORY_VERSION; None otherwise (the cleanup then trims this user's own programs only).
    pub async fn memory_helper(&self) -> Option<Arc<dyn MemoryHelper>> {
        let client = self.inner.ready_client(HELPER_MEMORY_VERSION).await?;
        if !client.supports(HelperClientFeature::MemoryTrim) {
            return None;
        }
        Some(Arc::new(ClientMemoryHelper(client)))
    }

    /// Why memory_helper() is or is not there, as last read (no helper is asked): what Settings › System says.
    pub fn memory_tier(&self) -> MemorySystemTier {
        self.inner.memory_tier()
    }

    /// PORT-NOTE: added for the tests (TS let the event loop turn a few times instead): waits until everything
    /// queued so far, by a caller, an event, a settings change or a timer, has ended.
    #[cfg(test)]
    pub(crate) async fn idle(&self) {
        let mut busy = self.inner.busy.subscribe();
        let _ = busy.wait_for(|queued| *queued == 0).await;
    }
}
