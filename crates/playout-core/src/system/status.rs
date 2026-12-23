//! The Windows system service (port of `src/main/system/status.ts`).

use std::future::Future;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use playout_shared::types::{
    PerfSample, PowerAction, PowerMode, SystemStatus, WindowsSettingsPage,
};
use tokio::runtime::Handle;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::{Instant, MissedTickBehavior};

use super::bluetooth::{read_bluetooth, NO_BLUETOOTH, RADIO_INIT};
use super::brightness::{read_brightness, set_brightness};
use super::network::{read_network, OFFLINE};
use super::perf::{create_perf_monitor, PerfMonitor, PerfMonitorOptions};
use super::power::{
    power_action, read_battery, read_power_mode, set_power_mode, MachinePowerAction, PowerActionIo,
};
use super::ps_worker::{create_ps_worker, PsRunner, PsWorker, PsWorkerOptions};
use super::types::{StatusListener, SystemService, SystemServiceBackend};
use super::volume::{read_volume, set_muted, set_volume, AUDIO_TYPE_INIT};
use super::windows_settings::{open_windows_settings, OpenExternal};
use crate::logger::Logger;

#[derive(Clone)]
pub struct SystemServiceOptions {
    pub log: Logger,
    /// Replace the PowerShell worker (tests).
    pub ps: Option<Arc<dyn PsRunner>>,
    /// Replace the commands behind power actions (tests).
    pub power_io: Option<PowerActionIo>,
    /// Replace the host's open_external (tests).
    pub open_external: Option<OpenExternal>,
    /// How long a status() result stays fresh (default 5 s).
    pub cache_ms: Option<u64>,
    /// Interval of the slow probes (Bluetooth, brightness, power mode) while polling (default 60 s).
    pub slow_interval_ms: Option<u64>,
    /// status() never takes longer than this; late probes keep their previous value (default 9 s).
    pub deadline_ms: Option<u64>,
}

impl SystemServiceOptions {
    /// The defaults.
    pub fn new(log: Logger) -> Self {
        SystemServiceOptions {
            log,
            ps: None,
            power_io: None,
            open_external: None,
            cache_ms: None,
            slow_interval_ms: None,
            deadline_ms: None,
        }
    }
}

const DEFAULT_CACHE_MS: u64 = 5_000;
const DEFAULT_SLOW_INTERVAL_MS: u64 = 60_000;
const DEFAULT_DEADLINE_MS: u64 = 9_000;
const DEFAULT_POLL_MS: u64 = 15_000;

/// Everything the worker needs compiled or loaded once per PowerShell process.
pub static WORKER_INIT: LazyLock<String> =
    LazyLock::new(|| format!("{AUDIO_TYPE_INIT}\n{RADIO_INIT}"));

/// `new Date(ms).toISOString()`.
fn iso(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn initial() -> SystemStatus {
    SystemStatus {
        battery: None,
        network: OFFLINE,
        bluetooth: NO_BLUETOOTH,
        volume: None,
        brightness: None,
        power_mode: None,
        updated_at: iso(chrono::DateTime::UNIX_EPOCH),
    }
}

/// The PowerShell host the probes run in: a test's, or a worker started when it is first needed.
struct PowerShellHost {
    log: Logger,
    injected: Option<Arc<dyn PsRunner>>,
    worker: Mutex<Option<PsWorker>>,
}

impl PowerShellHost {
    fn runner(&self) -> Arc<dyn PsRunner> {
        if let Some(runner) = &self.injected {
            return runner.clone();
        }
        // Polled every 15 s while the poll runs; once it stops (hidden to the tray) the host closes after a minute.
        let mut worker = self.worker.lock();
        let worker = worker.get_or_insert_with(|| {
            create_ps_worker(PsWorkerOptions {
                init: Some(WORKER_INIT.clone()),
                idle_ms: Some(60_000),
                ..PsWorkerOptions::new(self.log.clone())
            })
        });
        Arc::new(worker.clone())
    }

    fn dispose(&self) {
        let worker = self.worker.lock().take();
        if let Some(worker) = worker {
            worker.dispose();
        }
    }
}

/// A refresh under way, shared by everyone who asks meanwhile. The error is a task that panicked.
type Refresh = Shared<BoxFuture<'static, Result<SystemStatus, String>>>;

struct State {
    current: SystemStatus,
    last_full_at: Option<Instant>,
    last_slow_at: Option<Instant>,
    in_flight: Option<Refresh>,
    timer: Option<AbortHandle>,
    listener: Option<StatusListener>,
}

struct Inner {
    log: Logger,
    cache: Duration,
    slow_interval: Duration,
    deadline_ms: u64,
    power_io: Option<PowerActionIo>,
    open_external: Option<OpenExternal>,
    ps: Arc<PowerShellHost>,
    perf_monitor: PerfMonitor,
    /// The runtime the service was made on: the poll is also started from the window's events, which arrive on the
    /// host's own thread.
    runtime: Option<Handle>,
    state: Mutex<State>,
}

struct WindowsSystemService {
    inner: Arc<Inner>,
}

/// System bar data and controls. Every probe goes through one persistent PowerShell worker (ps_worker.rs): the
/// CoreAudio type and the WinRT radio helper are compiled once, so a full refresh costs ~100-400 ms warm instead
/// of ~1 s per probe with fresh processes. Probes are independent: one failing or timing out leaves the others
/// and the previous value of that field intact, and status() never fails.
pub fn create_system_service(options: SystemServiceOptions) -> SystemService {
    let SystemServiceOptions {
        log,
        ps,
        power_io,
        open_external,
        cache_ms,
        slow_interval_ms,
        deadline_ms,
    } = options;
    let ps = Arc::new(PowerShellHost {
        log: log.clone(),
        injected: ps,
        worker: Mutex::new(None),
    });
    let perf_monitor = create_perf_monitor(PerfMonitorOptions {
        ps: {
            let ps = ps.clone();
            Arc::new(move || ps.runner())
        },
        log: log.clone(),
        gpu_max_age_ms: None,
        cpu_window_ms: None,
        gpu_timeout_ms: None,
    });
    SystemService::new(Arc::new(WindowsSystemService {
        inner: Arc::new(Inner {
            log,
            cache: Duration::from_millis(cache_ms.unwrap_or(DEFAULT_CACHE_MS)),
            slow_interval: Duration::from_millis(
                slow_interval_ms.unwrap_or(DEFAULT_SLOW_INTERVAL_MS),
            ),
            deadline_ms: deadline_ms.unwrap_or(DEFAULT_DEADLINE_MS),
            power_io,
            open_external,
            ps,
            perf_monitor,
            runtime: Handle::try_current().ok(),
            state: Mutex::new(State {
                current: initial(),
                last_full_at: None,
                last_slow_at: None,
                in_flight: None,
                timer: None,
                listener: None,
            }),
        }),
    }))
}

impl Inner {
    fn spawn<T: Send + 'static>(
        &self,
        task: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        match &self.runtime {
            Some(runtime) => crate::main_process::spawn_awaited_on(runtime, task),
            None => crate::main_process::spawn_awaited(task),
        }
    }

    fn current(&self) -> SystemStatus {
        self.state.lock().current.clone()
    }

    /// Run a probe, keeping the previous value (and logging) when it fails.
    async fn probe<T>(
        &self,
        name: &str,
        run: impl Future<Output = anyhow::Result<T>>,
        previous: impl FnOnce(SystemStatus) -> T,
    ) -> T {
        match run.await {
            Ok(value) => value,
            Err(err) => {
                self.log.warn(format!("{name} probe failed: {err}"));
                previous(self.current())
            }
        }
    }

    async fn fast_probes(&self) {
        let runner = self.ps.runner();
        let ps = runner.as_ref();
        let (battery, network, volume) = tokio::join!(
            self.probe("battery", read_battery(ps, None), |s| s.battery),
            self.probe("network", read_network(ps, None), |s| s.network),
            self.probe("volume", read_volume(ps, None), |s| s.volume),
        );
        self.publish(|status| {
            status.battery = battery;
            status.network = network;
            status.volume = volume;
        });
    }

    async fn slow_probes(&self) {
        let runner = self.ps.runner();
        let ps = runner.as_ref();
        let (bluetooth, brightness, power_mode) = tokio::join!(
            self.probe("bluetooth", read_bluetooth(ps, None), |s| s.bluetooth),
            self.probe("brightness", read_brightness(ps, None), |s| s.brightness),
            self.probe("powerMode", read_power_mode(ps, None), |s| s.power_mode),
        );
        self.state.lock().last_slow_at = Some(Instant::now());
        self.publish(|status| {
            status.bluetooth = bluetooth;
            status.brightness = brightness;
            status.power_mode = power_mode;
        });
    }

    fn publish(&self, patch: impl FnOnce(&mut SystemStatus)) {
        let (status, listener) = {
            let mut state = self.state.lock();
            patch(&mut state.current);
            state.current.updated_at = iso(chrono::Utc::now());
            (state.current.clone(), state.listener.clone())
        };
        // Outside the lock: the listener may ask for the status itself.
        if let Some(listener) = listener {
            if let Err(panic) = crate::main_process::catch_panic(|| listener(status)) {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("panic");
                self.log
                    .error(format!("system status listener failed: {message}"));
            }
        }
    }

    /// Refresh the fast probes, and with `include_slow` the slow ones. The worker runs scripts one after another, so
    /// a stuck probe would delay everything behind it: a deadline publishes whatever has finished and lets the rest
    /// land on a later tick.
    fn refresh(self: &Arc<Self>, include_slow: bool) -> Refresh {
        let mut state = self.state.lock();
        if let Some(in_flight) = &state.in_flight {
            return in_flight.clone();
        }
        let started = Instant::now();
        // A task of its own: it goes on after the deadline.
        let all = {
            let inner = self.clone();
            self.spawn(async move {
                if include_slow {
                    tokio::join!(inner.fast_probes(), inner.slow_probes());
                    inner.state.lock().last_full_at = Some(Instant::now());
                } else {
                    inner.fast_probes().await;
                }
            })
        };
        let bounded = {
            let inner = self.clone();
            self.spawn(async move {
                let deadline = Duration::from_millis(inner.deadline_ms);
                let result = match tokio::time::timeout(deadline, all).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => {
                        inner.log.warn(format!(
                            "system status refresh exceeded {} ms; publishing partial results",
                            inner.deadline_ms
                        ));
                        Ok(())
                    }
                };
                let current = {
                    let mut state = inner.state.lock();
                    state.in_flight = None;
                    state.current.clone()
                };
                inner.log.debug(format!(
                    "system status refreshed in {} ms",
                    started.elapsed().as_millis()
                ));
                result.map(|()| current)
            })
        };
        let refresh = async move {
            match bounded.await {
                Ok(result) => result,
                Err(err) => Err(err.to_string()),
            }
        }
        .boxed()
        .shared();
        // The task takes the lock (held here) to clear this, so it cannot do so before it is set.
        state.in_flight = Some(refresh.clone());
        refresh
    }

    fn tick(self: &Arc<Self>) {
        let include_slow = self
            .state
            .lock()
            .last_slow_at
            .is_none_or(|at| at.elapsed() >= self.slow_interval);
        let refresh = self.refresh(include_slow);
        let log = self.log.clone();
        self.spawn(async move {
            if let Err(err) = refresh.await {
                log.error(format!("system status poll failed: {err}"));
            }
        });
    }

    async fn poll(weak: Weak<Inner>, interval_ms: u64) {
        let period = Duration::from_millis(interval_ms);
        let mut interval = tokio::time::interval_at(Instant::now() + period, period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            match weak.upgrade() {
                Some(inner) => inner.tick(),
                None => return,
            }
        }
    }

    async fn refresh_volume(&self) {
        let runner = self.ps.runner();
        let volume = self
            .probe("volume", read_volume(runner.as_ref(), None), |s| s.volume)
            .await;
        self.publish(|status| status.volume = volume);
    }
}

fn clear_timer(state: &mut State) {
    if let Some(timer) = state.timer.take() {
        timer.abort();
    }
}

#[async_trait]
impl SystemServiceBackend for WindowsSystemService {
    async fn status(&self) -> SystemStatus {
        let inner = &self.inner;
        {
            let state = inner.state.lock();
            if state
                .last_full_at
                .is_some_and(|at| at.elapsed() < inner.cache)
            {
                return state.current.clone();
            }
        }
        let refresh = inner.refresh(true);
        match refresh.await {
            Ok(status) => status,
            Err(err) => {
                inner.log.error(format!("system status failed: {err}"));
                inner.current()
            }
        }
    }

    fn start(&self, on_status: StatusListener, interval_ms: Option<u64>) {
        let inner = &self.inner;
        {
            let mut state = inner.state.lock();
            clear_timer(&mut state);
            state.listener = Some(on_status);
        }
        inner.tick();
        let interval_ms = interval_ms.unwrap_or(DEFAULT_POLL_MS).max(1_000);
        let timer = inner
            .spawn(Inner::poll(Arc::downgrade(inner), interval_ms))
            .abort_handle();
        let mut state = inner.state.lock();
        clear_timer(&mut state);
        state.timer = Some(timer);
    }

    fn pause(&self) {
        clear_timer(&mut self.inner.state.lock());
    }

    fn stop(&self) {
        {
            let mut state = self.inner.state.lock();
            clear_timer(&mut state);
            state.listener = None;
        }
        self.inner.ps.dispose();
    }

    async fn set_volume(&self, level: f64) -> anyhow::Result<()> {
        set_volume(self.inner.ps.runner().as_ref(), level, None).await?;
        self.inner.refresh_volume().await;
        Ok(())
    }

    async fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        set_muted(self.inner.ps.runner().as_ref(), muted, None).await?;
        self.inner.refresh_volume().await;
        Ok(())
    }

    async fn set_brightness(&self, percent: f64) -> anyhow::Result<()> {
        let inner = &self.inner;
        set_brightness(inner.ps.runner().as_ref(), percent, None).await?;
        let runner = inner.ps.runner();
        let brightness = inner
            .probe("brightness", read_brightness(runner.as_ref(), None), |s| {
                s.brightness
            })
            .await;
        inner.publish(|status| status.brightness = brightness);
        Ok(())
    }

    async fn set_power_mode(&self, mode: PowerMode) -> anyhow::Result<()> {
        let inner = &self.inner;
        set_power_mode(mode, inner.power_io.as_ref().map(|io| &io.run)).await?;
        let runner = inner.ps.runner();
        let power_mode = inner
            .probe("powerMode", read_power_mode(runner.as_ref(), None), |s| {
                s.power_mode
            })
            .await;
        inner.publish(|status| status.power_mode = power_mode);
        Ok(())
    }

    async fn power_action(&self, action: PowerAction) -> anyhow::Result<()> {
        let action = MachinePowerAction::try_from(action)?;
        power_action(action, &self.inner.log, self.inner.power_io.as_ref()).await
    }

    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> anyhow::Result<()> {
        open_windows_settings(page, self.inner.open_external.as_ref()).await
    }

    async fn perf(&self) -> PerfSample {
        self.inner.perf_monitor.sample().await
    }
}
