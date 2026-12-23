// The system service for Android (main/system/types.ts SystemService): battery, network, volume and brightness for
// the status bar and the quick panel, read from and set through the shell.

use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::types::{
    PerfSample, PowerAction, PowerMode, SystemStatus, WindowsSettingsPage,
};
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tracing::warn;

use super::native::{call_as, NativeBridge, NativeError, NativeStatus, Unsubscribe};
use crate::js::now_iso;

const POLL_MS: u64 = 15_000;

type StatusListener = Arc<dyn Fn(SystemStatus) + Send + Sync>;

pub struct CreateAndroidSystemOptions {
    pub native: Arc<dyn NativeBridge>,
}

pub struct AndroidSystem {
    native: Arc<dyn NativeBridge>,
    timer: Mutex<Option<JoinHandle<()>>>,
    listener: Mutex<Option<StatusListener>>,
    /// The runtime the service was made on: the shell reports its events from its own thread.
    runtime: Handle,
    this: Weak<AndroidSystem>,
    subscriptions: Mutex<Vec<Unsubscribe>>,
}

/// Must be called on a Tokio runtime (the status is read and pushed on it).
pub fn create_android_system(deps: CreateAndroidSystemOptions) -> Arc<AndroidSystem> {
    let system = Arc::new_cyclic(|this: &Weak<AndroidSystem>| AndroidSystem {
        native: deps.native,
        timer: Mutex::new(None),
        listener: Mutex::new(None),
        runtime: Handle::current(),
        this: this.clone(),
        subscriptions: Mutex::new(Vec::new()),
    });
    // The shell reports battery, network and volume changes as they happen; the poll is the fallback.
    let on_push = |system: &Arc<AndroidSystem>| -> Arc<dyn Fn(&Value) + Send + Sync> {
        let this = Arc::downgrade(system);
        Arc::new(move |_: &Value| {
            if let Some(this) = this.upgrade() {
                this.push();
            }
        })
    };
    let status = system.native.on("status", on_push(&system));
    let resume = system.native.on("resume", on_push(&system));
    system.subscriptions.lock().extend([status, resume]);
    system
}

impl AndroidSystem {
    /// Current status (battery, network, Bluetooth, volume, brightness).
    pub async fn status(&self) -> Result<SystemStatus, NativeError> {
        let s: NativeStatus = call_as(&*self.native, "sys.status", vec![]).await?;
        Ok(SystemStatus {
            battery: s.battery,
            network: s.network,
            bluetooth: s.bluetooth,
            volume: s.volume,
            brightness: s.brightness,
            // Android has no user-facing power plans.
            power_mode: None,
            updated_at: now_iso(),
        })
    }

    fn push(&self) {
        let Some(listener) = self.listener.lock().clone() else {
            return;
        };
        let Some(this) = self.this.upgrade() else {
            return;
        };
        self.runtime.spawn(async move {
            match this.status().await {
                Ok(status) => listener(status),
                Err(err) => warn!("system: system status failed: {err}"),
            }
        });
    }

    /// Start periodic polling; `on_status` receives every refreshed status.
    pub fn start(&self, on_status: StatusListener, interval_ms: Option<u64>) {
        let interval_ms = interval_ms.unwrap_or(POLL_MS);
        *self.listener.lock() = Some(on_status);
        let this = self.this.clone();
        let timer = self.runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                match this.upgrade() {
                    Some(this) => this.push(),
                    None => return,
                }
            }
        });
        if let Some(old) = self.timer.lock().replace(timer) {
            old.abort();
        }
        self.push();
    }

    pub fn stop(&self) {
        if let Some(timer) = self.timer.lock().take() {
            timer.abort();
        }
        *self.listener.lock() = None;
    }

    pub async fn set_volume(&self, level: f64) -> Result<(), NativeError> {
        self.native
            .call("sys.setVolume", vec![json!(level)])
            .await?;
        self.push();
        Ok(())
    }

    pub async fn set_muted(&self, muted: bool) -> Result<(), NativeError> {
        self.native.call("sys.setMuted", vec![json!(muted)]).await?;
        self.push();
        Ok(())
    }

    pub async fn set_brightness(&self, percent: f64) -> Result<(), NativeError> {
        self.native
            .call("sys.setBrightness", vec![json!(percent)])
            .await?;
        self.push();
        Ok(())
    }

    pub async fn set_power_mode(&self, _mode: PowerMode) -> anyhow::Result<()> {
        anyhow::bail!("Android has no power modes to switch between.")
    }

    // Sleep, restart and shut down belong to Android's own power menu.
    pub async fn power_action(&self, _action: PowerAction) -> Result<(), NativeError> {
        self.native
            .call("sys.openSettings", vec![json!("power")])
            .await?;
        Ok(())
    }

    pub async fn open_windows_settings(
        &self,
        page: WindowsSettingsPage,
    ) -> Result<(), NativeError> {
        self.native
            .call("sys.openSettings", vec![json!(page.as_str())])
            .await?;
        Ok(())
    }

    pub async fn perf(&self) -> Result<PerfSample, NativeError> {
        let s: NativeStatus = call_as(&*self.native, "sys.status", vec![]).await?;
        Ok(PerfSample {
            cpu_percent: None,
            memory_used_mb: s.memory_used_mb,
            memory_total_mb: s.memory_total_mb,
            gpu_percent: None,
            updated_at: now_iso(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::native_fake::create_fake_native;
    use playout_shared::types::SystemStatusNetworkKind;

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn the_status_is_the_shell_s_without_a_power_mode() {
        let native = create_fake_native();
        let system = create_android_system(CreateAndroidSystemOptions {
            native: native.clone(),
        });
        let status = system.status().await.unwrap();
        assert_eq!(status.battery.unwrap().percent, 76.0);
        assert_eq!(status.network.kind, SystemStatusNetworkKind::Wifi);
        assert_eq!(status.volume.unwrap().level, 60.0);
        assert_eq!(status.brightness, Some(80.0));
        assert_eq!(status.power_mode, None);
        let perf = system.perf().await.unwrap();
        assert_eq!((perf.cpu_percent, perf.gpu_percent), (None, None));
        assert_eq!(
            (perf.memory_used_mb, perf.memory_total_mb),
            (Some(3200.0), Some(8000.0))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_listener_hears_the_start_the_poll_the_shell_and_every_change() {
        let native = create_fake_native();
        let system = create_android_system(CreateAndroidSystemOptions {
            native: native.clone(),
        });
        let heard = Arc::new(Mutex::new(Vec::<SystemStatus>::new()));
        // Nobody listens yet: a change is made, nothing is pushed.
        system.set_volume(10.0).await.unwrap();
        settle().await;
        assert!(heard.lock().is_empty());

        system.start(
            {
                let heard = heard.clone();
                Arc::new(move |status| heard.lock().push(status))
            },
            None,
        );
        settle().await;
        assert_eq!(heard.lock().len(), 1);
        tokio::time::sleep(Duration::from_millis(POLL_MS + 10)).await;
        settle().await;
        assert_eq!(heard.lock().len(), 2);
        native.emit("status", json!({}));
        settle().await;
        native.emit("resume", json!({}));
        settle().await;
        assert_eq!(heard.lock().len(), 4);
        system.set_muted(true).await.unwrap();
        system.set_brightness(33.0).await.unwrap();
        settle().await;
        let last = heard.lock().last().cloned().unwrap();
        assert_eq!(last.volume.unwrap().muted, true);
        assert_eq!(last.brightness, Some(33.0));
        assert_eq!(heard.lock().len(), 6);

        system.stop();
        native.emit("status", json!({}));
        tokio::time::sleep(Duration::from_millis(POLL_MS * 3)).await;
        settle().await;
        assert_eq!(heard.lock().len(), 6);
    }

    #[tokio::test]
    async fn power_belongs_to_android() {
        let native = create_fake_native();
        let system = create_android_system(CreateAndroidSystemOptions {
            native: native.clone(),
        });
        assert_eq!(
            system
                .set_power_mode(PowerMode::Performance)
                .await
                .unwrap_err()
                .to_string(),
            "Android has no power modes to switch between."
        );
        system.power_action(PowerAction::Shutdown).await.unwrap();
        system
            .open_windows_settings(WindowsSettingsPage::Bluetooth)
            .await
            .unwrap();
        assert_eq!(
            native.calls_of("sys.openSettings"),
            vec![vec![json!("power")], vec![json!("bluetooth")]]
        );
    }
}
