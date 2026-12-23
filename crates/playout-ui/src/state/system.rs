//! System store: status bar data (battery, network, Bluetooth, volume, brightness, power mode), the running
//! game session and the latest performance sample. Fed by 'system:status', 'session:started' and
//! 'session:ended' events; battery changes also arrive instantly through the page's battery API. The port of
//! state/system.ts.
//!
//! Importing the module subscribed to those events and the battery: [`init`].

use std::cell::{Cell, RefCell};

use playout_shared::api::RunningGame;
use playout_shared::types::{
    PerfSample, PlayOutEvent, PlayOutEventName, PowerMode, SystemStatus, SystemStatusBattery,
    SystemStatusBluetooth, SystemStatusNetwork, SystemStatusVolume,
};

use crate::api::client::api;
use crate::api_ctx;
use crate::dom::{self, BatteryState};
use crate::lib::format::intl::js_round;
use crate::lib::log::{create_log, Log};
use crate::store::{create, StoreApi};
use crate::window_local::WindowLocal;

const LOG: Log = create_log("system");

#[derive(Debug, Clone, PartialEq)]
pub struct RunningSession {
    pub game_id: String,
    pub started_at: String,
}

impl From<RunningGame> for RunningSession {
    fn from(running: RunningGame) -> Self {
        Self {
            game_id: running.game_id,
            started_at: running.started_at,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SystemState {
    pub status: Option<SystemStatus>,
    pub running: Option<RunningSession>,
    pub perf: Option<PerfSample>,
}

/// `Partial<SystemStatus>`: the fields to change (`Some(None)` for one that has no value now).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SystemStatusPatch {
    pub battery: Option<Option<SystemStatusBattery>>,
    pub network: Option<SystemStatusNetwork>,
    pub bluetooth: Option<SystemStatusBluetooth>,
    pub volume: Option<Option<SystemStatusVolume>>,
    pub brightness: Option<Option<f64>>,
    pub power_mode: Option<Option<PowerMode>>,
    pub updated_at: Option<String>,
}

impl SystemStatusPatch {
    /// `{ ...status, ...patch }`.
    fn apply_to(self, status: &mut SystemStatus) {
        if let Some(battery) = self.battery {
            status.battery = battery;
        }
        if let Some(network) = self.network {
            status.network = network;
        }
        if let Some(bluetooth) = self.bluetooth {
            status.bluetooth = bluetooth;
        }
        if let Some(volume) = self.volume {
            status.volume = volume;
        }
        if let Some(brightness) = self.brightness {
            status.brightness = brightness;
        }
        if let Some(power_mode) = self.power_mode {
            status.power_mode = power_mode;
        }
        if let Some(updated_at) = self.updated_at {
            status.updated_at = updated_at;
        }
    }
}

pub static SYSTEM_STORE: StoreApi<SystemState> = create(SystemState::default);

/// `useSystemStore(selector)`.
pub fn use_system_store<S: PartialEq + 'static>(
    selector: impl Fn(&SystemState) -> S + 'static,
) -> S {
    SYSTEM_STORE.use_select(selector)
}

impl StoreApi<SystemState> {
    /// Fetch status and the running game.
    pub async fn refresh(&'static self) {
        let api = api();
        let (status, running) = futures::join!(api.get_system_status(), api.get_running_game());
        match status {
            Ok(status) => {
                let status = with_battery(status);
                self.set_state(|s| s.status = Some(status));
            }
            Err(err) => LOG.error(format_args!("getSystemStatus failed: {err}")),
        }
        match running {
            Ok(running) => self.set_state(|s| s.running = running.map(RunningSession::from)),
            Err(err) => LOG.error(format_args!("getRunningGame failed: {err}")),
        }
    }

    /// Fetch a CPU/RAM sample (quick panel polls this while open).
    pub async fn refresh_perf(&'static self) {
        match api().get_perf_sample().await {
            Ok(perf) => self.set_state(|s| s.perf = Some(perf)),
            Err(err) => LOG.error(format_args!("getPerfSample failed: {err}")),
        }
    }

    /// Merge a partial status locally (e.g. after set_volume) so the UI updates before the next poll.
    pub fn patch_status(&'static self, patch: SystemStatusPatch) {
        self.set_state_if(|s| {
            let Some(status) = &mut s.status else {
                return false;
            };
            patch.apply_to(status);
            true
        });
    }
}

// --- instant battery updates through the Battery Status API ------------------------------------------

/// The page's battery reading, once there is one.
static BATTERY: WindowLocal<RefCell<Option<BatteryState>>> =
    WindowLocal::new(|| RefCell::new(None));

/// Overlay the page's live battery reading (when available) on a polled status.
fn with_battery(mut status: SystemStatus) -> SystemStatus {
    if let (Some(live), Some(battery)) = (BATTERY.cloned(), &mut status.battery) {
        if battery.present {
            battery.percent = js_round(live.level * 100.0);
            battery.charging = live.charging;
        }
    }
    status
}

fn on_battery_change() {
    let current = SYSTEM_STORE.get_state().status.clone();
    if let Some(current) =
        current.filter(|status| status.battery.as_ref().is_some_and(|b| b.present))
    {
        let status = with_battery(current);
        SYSTEM_STORE.set_state(|s| s.status = Some(status));
    }
}

/// What importing the module did: the core's events and the page's battery go into the store. Runs once per window.
pub fn init() {
    static DONE: WindowLocal<Cell<bool>> = WindowLocal::new(|| Cell::new(false));
    if DONE.replace(true) {
        return;
    }
    // Never stopped: they live as long as the window.
    let _ = api_ctx::on(PlayOutEventName::SystemStatus, |event| {
        let PlayOutEvent::SystemStatus(status) = event else {
            return;
        };
        let status = with_battery(status.clone());
        SYSTEM_STORE.set_state(|s| s.status = Some(status));
    });
    let _ = api_ctx::on(PlayOutEventName::SessionStarted, |event| {
        let PlayOutEvent::SessionStarted(started) = event else {
            return;
        };
        let running = RunningSession {
            game_id: started.game_id.clone(),
            started_at: started.started_at.clone(),
        };
        SYSTEM_STORE.set_state(|s| s.running = Some(running));
    });
    let _ = api_ctx::on(PlayOutEventName::SessionEnded, |event| {
        let PlayOutEvent::SessionEnded(ended) = event else {
            return;
        };
        SYSTEM_STORE.set_state_if(|s| {
            s.running
                .take_if(|running| running.game_id == ended.game_id)
                .is_some()
        });
    });
    // PORT-NOTE: the original logged a page without the battery API; here nothing ever arrives from one.
    let _ = dom::watch_battery(|state| {
        BATTERY.set(Some(state));
        on_battery_change();
    });
}
