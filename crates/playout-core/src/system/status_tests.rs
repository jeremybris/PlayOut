// Port of src/main/system/status.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    PowerAction, PowerMode, SystemStatus, SystemStatusBattery, SystemStatusBluetooth,
    SystemStatusNetworkKind, SystemStatusVolume, WindowsSettingsPage,
};
use regex::Regex;
use serde_json::{json, Value};

use super::power::{CommandResult, PowerActionIo};
use super::ps_worker::{PsRunOptions, PsRunner};
use super::status::{create_system_service, SystemServiceOptions};
use super::types::{StatusListener, SystemService};
use crate::logger::Logger;

/// A PowerShell stand-in that answers each probe script by a keyword it contains.
#[derive(Default)]
struct FakeRunner {
    fail: Option<Regex>,
    delay_ms: u64,
    scripts: Mutex<Vec<String>>,
}

impl FakeRunner {
    fn count(&self) -> usize {
        self.scripts.lock().len()
    }

    fn count_of(&self, part: &str) -> usize {
        self.scripts
            .lock()
            .iter()
            .filter(|script| script.contains(part))
            .count()
    }
}

#[async_trait]
impl PsRunner for FakeRunner {
    async fn run(&self, script: &str, _options: Option<PsRunOptions>) -> anyhow::Result<Value> {
        self.scripts.lock().push(script.to_string());
        if self.delay_ms > 0 {
            sleep(self.delay_ms).await;
        }
        if self.fail.as_ref().is_some_and(|fail| fail.is_match(script)) {
            let start: String = script.chars().take(30).collect();
            anyhow::bail!("fake failure for {}", start.trim());
        }
        Ok(if script.contains("Win32_Battery") {
            json!({
                "battery": { "BatteryStatus": 2, "EstimatedChargeRemaining": 79 },
                "status": { "PowerOnline": true, "Charging": false }
            })
        } else if script.contains("Get-NetConnectionProfile") {
            json!({
                "profiles": {
                    "Name": "Home",
                    "InterfaceAlias": "Wi-Fi",
                    "IPv4Connectivity": 4,
                    "IPv6Connectivity": 4
                },
                "wlan": "    Name : Wi-Fi\n    State : connected\n    SSID : Home\n    Signal : 80%\n"
            })
        } else if script.contains("PlayOut.Audio]::GetVolume") {
            json!({ "level": 36, "muted": false })
        } else if script.contains("GetRadiosAsync") {
            json!({ "source": "radios", "radios": [{ "Name": "Bluetooth", "Kind": 3, "State": 1 }] })
        } else if script.contains("WmiMonitorBrightness") {
            json!({ "brightness": 25 })
        } else if script.contains("ActiveOverlayAcPowerScheme") {
            json!({
                "ac": "00000000-0000-0000-0000-000000000000",
                "dc": "961cc777-2547-4f9d-8174-7d86181b8a7a",
                "onBattery": false
            })
        } else if script.contains("GPUEngine") {
            json!({ "gpu": 7 })
        } else {
            Value::Null
        })
    }
}

async fn sleep(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn wait_until(check: impl Fn() -> bool, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while !check() {
        assert!(
            Instant::now() <= deadline,
            "timed out waiting for condition"
        );
        sleep(10).await;
    }
}

fn options(ps: &Arc<FakeRunner>) -> SystemServiceOptions {
    SystemServiceOptions {
        ps: Some(ps.clone()),
        cache_ms: Some(50),
        ..SystemServiceOptions::new(Logger::silent())
    }
}

/// Stops the service at the end of the test (`afterEach`).
struct Stopped(SystemService);

impl std::ops::Deref for Stopped {
    type Target = SystemService;

    fn deref(&self) -> &SystemService {
        &self.0
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        self.0.stop();
    }
}

fn service(options: SystemServiceOptions) -> Stopped {
    Stopped(create_system_service(options))
}

type Published = Arc<Mutex<Vec<SystemStatus>>>;

fn listener() -> (StatusListener, Published) {
    let published: Published = Arc::default();
    let sink = published.clone();
    (
        Arc::new(move |status: SystemStatus| sink.lock().push(status)),
        published,
    )
}

const VOLUME: SystemStatusVolume = SystemStatusVolume {
    level: 36.0,
    muted: false,
};
const BLUETOOTH_ON: SystemStatusBluetooth = SystemStatusBluetooth {
    available: true,
    on: true,
};

// describe('system service with a fake PowerShell')

#[tokio::test]
async fn merges_every_probe_into_one_status_and_caches_it() {
    let ps = Arc::new(FakeRunner::default());
    let s = service(options(&ps));
    let status = s.status().await;
    assert_eq!(
        status.battery,
        Some(SystemStatusBattery {
            present: true,
            percent: 79.0,
            charging: true
        })
    );
    assert!(status.network.connected);
    assert_eq!(status.network.kind, SystemStatusNetworkKind::Wifi);
    assert_eq!(status.network.ssid.as_deref(), Some("Home"));
    assert_eq!(status.network.signal, Some(80.0));
    assert_eq!(status.bluetooth, BLUETOOTH_ON);
    assert_eq!(status.volume, Some(VOLUME));
    assert_eq!(status.brightness, Some(25.0));
    assert_eq!(status.power_mode, Some(PowerMode::Balanced));
    let updated = chrono::DateTime::parse_from_rfc3339(&status.updated_at).unwrap();
    assert!(updated.timestamp_millis() > chrono::Utc::now().timestamp_millis() - 5_000);
    let runs = ps.count();
    assert_eq!(runs, 6);
    assert_eq!(s.status().await, status);
    assert_eq!(ps.count(), runs);
    sleep(60).await;
    s.status().await;
    assert_eq!(ps.count(), runs + 6);
}

#[tokio::test]
async fn keeps_the_other_fields_when_one_probe_fails_and_never_rejects() {
    let ps = Arc::new(FakeRunner {
        fail: Some(Regex::new("GetRadiosAsync|Win32_Battery").unwrap()),
        ..Default::default()
    });
    let s = service(options(&ps));
    let status = s.status().await;
    assert_eq!(status.battery, None);
    assert_eq!(
        status.bluetooth,
        SystemStatusBluetooth {
            available: false,
            on: false
        }
    );
    assert_eq!(status.volume, Some(VOLUME));
    assert_eq!(status.network.kind, SystemStatusNetworkKind::Wifi);
}

#[tokio::test]
async fn publishes_partial_results_when_probes_exceed_the_deadline() {
    let ps = Arc::new(FakeRunner {
        delay_ms: 300,
        ..Default::default()
    });
    let s = service(SystemServiceOptions {
        deadline_ms: Some(100),
        ..options(&ps)
    });
    let t0 = Instant::now();
    let status = s.status().await;
    assert!(t0.elapsed() < Duration::from_millis(250));
    assert_eq!(status.volume, None);
    // The late answers still land afterwards.
    sleep(400).await;
    assert_eq!(s.status().await.volume, Some(VOLUME));
}

#[tokio::test]
async fn polls_the_fast_probes_every_interval_and_the_slow_ones_every_slow_interval() {
    let ps = Arc::new(FakeRunner::default());
    let s = service(SystemServiceOptions {
        cache_ms: Some(0),
        // Longer than one poll, shorter than two: the slow probes run on the first and third tick only.
        slow_interval_ms: Some(1_500),
        ..options(&ps)
    });
    let (on_status, published) = listener();
    s.start(on_status, Some(1_000));
    wait_until(|| published.lock().len() >= 2, 3_000).await;
    let slow = || ps.count_of("GetRadiosAsync");
    let fast = || ps.count_of("Win32_Battery");
    assert_eq!(slow(), 1);
    assert_eq!(fast(), 1);
    wait_until(|| fast() >= 2, 2_500).await;
    assert_eq!(slow(), 1);
    wait_until(|| fast() >= 3, 2_500).await;
    assert_eq!(slow(), 2);
    s.stop();
    let after = ps.count();
    sleep(1_100).await;
    assert_eq!(ps.count(), after);
    let last = published.lock().last().cloned().expect("a status");
    assert_eq!(last.volume, Some(VOLUME));
    assert_eq!(last.bluetooth, BLUETOOTH_ON);
}

#[tokio::test]
async fn refreshes_the_changed_field_and_publishes_after_a_setter() {
    let ps = Arc::new(FakeRunner::default());
    let s = service(options(&ps));
    let (on_status, published) = listener();
    s.start(on_status, Some(60_000));
    wait_until(|| published.lock().len() >= 2, 3_000).await;
    let before = published.lock().len();
    s.set_volume(50.0).await.unwrap();
    assert!(ps.count_of("SetVolume([float]0.5000)") > 0);
    s.set_muted(true).await.unwrap();
    assert!(ps.count_of("SetMute($true)") > 0);
    s.set_brightness(70.0).await.unwrap();
    assert!(ps.count_of("Brightness = [byte]70") > 0);
    assert_eq!(published.lock().len(), before + 3);
}

// PORT-NOTE: added. Pausing stops the poll and keeps the listener.
#[tokio::test]
async fn pausing_keeps_the_listener() {
    let ps = Arc::new(FakeRunner::default());
    let s = service(options(&ps));
    let (on_status, published) = listener();
    s.start(on_status, Some(60_000));
    wait_until(|| published.lock().len() >= 2, 3_000).await;
    s.pause();
    sleep(60).await;
    let before = published.lock().len();
    s.status().await;
    assert_eq!(published.lock().len(), before + 2);
}

#[tokio::test]
async fn runs_power_mode_power_actions_and_settings_links_through_the_injected_commands() {
    fn done() -> CommandResult {
        CommandResult {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
    let commands: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let opened: Arc<Mutex<Vec<String>>> = Arc::default();
    let sleeps = Arc::new(AtomicUsize::new(0));
    let ps = Arc::new(FakeRunner::default());
    let s = service(SystemServiceOptions {
        power_io: Some(PowerActionIo {
            run: {
                let commands = commands.clone();
                Arc::new(
                    move |file: &str,
                          args: &[String],
                          _timeout_ms: u64|
                          -> BoxFuture<'static, CommandResult> {
                        let mut command = vec![file.to_string()];
                        command.extend(args.iter().cloned());
                        commands.lock().push(command);
                        async { done() }.boxed()
                    },
                )
            },
            sleep: {
                let sleeps = sleeps.clone();
                Arc::new(move || -> BoxFuture<'static, CommandResult> {
                    sleeps.fetch_add(1, Ordering::SeqCst);
                    async { done() }.boxed()
                })
            },
        }),
        open_external: Some({
            let opened = opened.clone();
            Arc::new(move |uri: &str| {
                opened.lock().push(uri.to_string());
                async { Ok(()) }.boxed()
            })
        }),
        ..options(&ps)
    });
    s.set_power_mode(PowerMode::Efficiency).await.unwrap();
    s.power_action(PowerAction::Restart).await.unwrap();
    s.power_action(PowerAction::Sleep).await.unwrap();
    s.open_windows_settings(WindowsSettingsPage::Power)
        .await
        .unwrap();
    assert_eq!(
        *commands.lock(),
        [
            vec![
                "powercfg.exe",
                "/overlaysetactive",
                "961cc777-2547-4f9d-8174-7d86181b8a7a"
            ],
            vec!["shutdown.exe", "/r", "/t", "0"]
        ]
    );
    assert_eq!(sleeps.load(Ordering::SeqCst), 1);
    assert_eq!(*opened.lock(), ["ms-settings:powersleep"]);
    let perf = s.perf().await;
    assert!(perf.memory_total_mb.expect("a total") > 0.0);
}

// describe('system service on this machine')
#[cfg(windows)]
#[tokio::test]
async fn reads_the_full_status_through_the_real_worker_within_its_deadline() {
    use super::ps_worker_tests::capture_logs;

    // No cache so the second call measures a real warm refresh through the worker. The service publishes partial
    // results after its 9 s deadline; the cold bound leaves room for PowerShell start-up under full-suite load.
    // A refresh cut short by the deadline is a designed outcome: it publishes what has landed and keeps the
    // previous (here: initial) value of the rest, so only two complete refreshes are compared field by field.
    let (log, logs) = capture_logs();
    let warnings = || logs.of(tracing::Level::WARN);
    let partial_since = |from: usize| {
        warnings()[from..]
            .iter()
            .any(|w| w.contains("publishing partial results"))
    };
    let s = service(SystemServiceOptions {
        cache_ms: Some(0),
        ..SystemServiceOptions::new(log)
    });
    let percent = |value: f64| (0.0..=100.0).contains(&value);
    let t0 = Instant::now();
    let status = s.status().await;
    let cold = t0.elapsed();
    let cold_partial = partial_since(0);
    assert!(cold < Duration::from_secs(20), "{cold:?}");

    // The kinds, flags and modes the TS checked are enums and booleans here.
    assert!(status.volume.as_ref().is_none_or(|v| percent(v.level)));
    assert!(status.brightness.is_none_or(percent));
    assert!(chrono::DateTime::parse_from_rfc3339(&status.updated_at).is_ok());

    sleep(60).await;
    let warm_from = warnings().len();
    let t1 = Instant::now();
    let warm_status = s.status().await;
    let warm = t1.elapsed();
    let warm_partial = partial_since(warm_from);
    assert!(warm < Duration::from_secs(10), "{warm:?}");
    if !cold_partial && !warm_partial {
        assert_eq!(warm_status.network.kind, status.network.kind);
    }
    println!(
        "[system] cold {cold:?} (partial: {cold_partial}), warm {warm:?} (partial: {warm_partial}): {}",
        serde_json::to_string(&warm_status).unwrap()
    );
}
