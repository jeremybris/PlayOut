//! The system bar's service as the rest of the app sees it (port of `src/main/system/types.ts`).

use std::sync::Arc;

use async_trait::async_trait;
use playout_shared::types::{
    PerfSample, PowerAction, PowerMode, SystemStatus, WindowsSettingsPage,
};

use crate::logger::Logger;

/// Receives every refreshed status ([`SystemService::start`]).
pub type StatusListener = Arc<dyn Fn(SystemStatus) + Send + Sync>;

/// What a platform's system service does: Windows (`status.rs`) and Linux (`linux.rs`) each have one, and
/// [`SystemService`] is the handle the app holds.
///
/// PORT-NOTE: in TypeScript `SystemService` itself was this interface. The app keeps the service as one concrete
/// type (`Arc<SystemService>`), so the interface has a name of its own here; the methods and their meaning are
/// those documented on [`SystemService`].
#[async_trait]
pub trait SystemServiceBackend: Send + Sync {
    async fn status(&self) -> SystemStatus;
    fn start(&self, on_status: StatusListener, interval_ms: Option<u64>);
    fn stop(&self);
    /// Without a pause of its own a service stops.
    fn pause(&self) {
        self.stop();
    }
    async fn set_volume(&self, level: f64) -> anyhow::Result<()>;
    async fn set_muted(&self, muted: bool) -> anyhow::Result<()>;
    async fn set_brightness(&self, percent: f64) -> anyhow::Result<()>;
    async fn set_power_mode(&self, mode: PowerMode) -> anyhow::Result<()>;
    async fn power_action(&self, action: PowerAction) -> anyhow::Result<()>;
    async fn open_windows_settings(&self, page: WindowsSettingsPage) -> anyhow::Result<()>;
    async fn perf(&self) -> PerfSample;
}

/// System bar data and controls. Cheap to clone; every clone is the same service.
#[derive(Clone)]
pub struct SystemService {
    backend: Arc<dyn SystemServiceBackend>,
}

impl SystemService {
    pub fn new(backend: Arc<dyn SystemServiceBackend>) -> Self {
        SystemService { backend }
    }

    /// Current status (battery, network, Bluetooth, volume, brightness, power mode). Cached for a few seconds;
    /// never fails (a probe that does keeps its previous value).
    pub async fn status(&self) -> SystemStatus {
        self.backend.status().await
    }

    /// Start periodic polling; `on_status` receives every refreshed status. `None`: every 15 s.
    pub fn start(&self, on_status: StatusListener, interval_ms: Option<u64>) {
        self.backend.start(on_status, interval_ms);
    }

    pub fn stop(&self) {
        self.backend.stop();
    }

    /// Stop the poll only: the listener stays (a status() call, e.g. the overlay's battery, still sends
    /// 'system:status') and so does the PowerShell host, which closes on its own once idle. Hidden to the tray.
    /// A platform without a pause of its own stops.
    pub fn pause(&self) {
        self.backend.pause();
    }

    pub async fn set_volume(&self, level: f64) -> anyhow::Result<()> {
        self.backend.set_volume(level).await
    }

    pub async fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        self.backend.set_muted(muted).await
    }

    pub async fn set_brightness(&self, percent: f64) -> anyhow::Result<()> {
        self.backend.set_brightness(percent).await
    }

    pub async fn set_power_mode(&self, mode: PowerMode) -> anyhow::Result<()> {
        self.backend.set_power_mode(mode).await
    }

    /// Sleep, hibernate, restart or shut down the machine ('exit' and 'minimize' are handled by the app: here they
    /// are an error).
    pub async fn power_action(&self, action: PowerAction) -> anyhow::Result<()> {
        self.backend.power_action(action).await
    }

    pub async fn open_windows_settings(&self, page: WindowsSettingsPage) -> anyhow::Result<()> {
        self.backend.open_windows_settings(page).await
    }

    pub async fn perf(&self) -> PerfSample {
        self.backend.perf().await
    }
}

/// What every platform's service takes.
#[derive(Debug, Clone)]
pub struct SystemDeps {
    pub log: Logger,
}
