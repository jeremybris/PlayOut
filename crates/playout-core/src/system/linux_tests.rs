// Port of src/main/system/linux.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::{
    PowerAction, PowerMode, SystemStatusBattery, SystemStatusBluetooth, SystemStatusNetwork,
    SystemStatusNetworkKind, SystemStatusVolume,
};

use super::linux::{
    create_linux_system_service, parse_amixer_volume, parse_nmcli, parse_pactl_volume,
    parse_power_profile, parse_proc_wireless, parse_wpctl_volume, read_linux_battery,
    read_linux_bluetooth, read_linux_brightness, set_linux_brightness, split_nmcli, CommandResult,
    LinuxSystemIo, LinuxSystemOptions,
};
use super::types::SystemService;
use crate::logger::Logger;

type RunFn = Box<dyn Fn(&str, &[&str]) -> CommandResult + Send + Sync>;

/// A fake sysfs: files by path; a directory is every path below it.
struct FakeIo {
    files: Vec<(String, String)>,
    run: RunFn,
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl LinuxSystemIo for FakeIo {
    async fn run(&self, file: &str, args: &[&str], _timeout_ms: Option<u64>) -> CommandResult {
        let mut call = vec![file];
        call.extend_from_slice(args);
        self.calls.lock().push(call.join(" "));
        (self.run)(file, args)
    }

    async fn read_text(&self, path: &str) -> Option<String> {
        let (_, text) = self.files.iter().find(|(file, _)| file == path)?;
        Some(text.trim().to_string())
    }

    async fn read_dir(&self, path: &str) -> Vec<String> {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let mut names: Vec<String> = Vec::new();
        for (file, _) in &self.files {
            let Some(rest) = file.strip_prefix(&prefix) else {
                continue;
            };
            let name = rest.split('/').next().unwrap_or_default().to_string();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

impl FakeIo {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

fn answer(ok: bool, stdout: &str) -> CommandResult {
    CommandResult {
        ok,
        stdout: stdout.to_string(),
    }
}

fn fake_io_running(
    files: &[(&str, &str)],
    run: impl Fn(&str, &[&str]) -> CommandResult + Send + Sync + 'static,
) -> Arc<FakeIo> {
    Arc::new(FakeIo {
        files: files
            .iter()
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect(),
        run: Box::new(run),
        calls: Mutex::default(),
    })
}

/// No tool exists.
fn fake_io(files: &[(&str, &str)]) -> Arc<FakeIo> {
    fake_io_running(files, |_file, _args| answer(false, ""))
}

fn service(io: Arc<FakeIo>) -> SystemService {
    create_linux_system_service(LinuxSystemOptions {
        log: Logger::silent(),
        io: Some(io),
        cache_ms: None,
        slow_interval_ms: None,
    })
}

fn volume(level: f64, muted: bool) -> Option<SystemStatusVolume> {
    Some(SystemStatusVolume { level, muted })
}

fn bluetooth(available: bool, on: bool) -> SystemStatusBluetooth {
    SystemStatusBluetooth { available, on }
}

fn network(connected: bool, kind: SystemStatusNetworkKind) -> SystemStatusNetwork {
    SystemStatusNetwork {
        connected,
        kind,
        ssid: None,
        signal: None,
    }
}

// describe('battery')

#[tokio::test]
async fn reads_the_system_battery_and_skips_a_device_battery() {
    let io = fake_io(&[
        ("/sys/class/power_supply/AC/type", "Mains"),
        ("/sys/class/power_supply/hidpp_battery_0/type", "Battery"),
        ("/sys/class/power_supply/hidpp_battery_0/scope", "Device"),
        ("/sys/class/power_supply/hidpp_battery_0/capacity", "12"),
        ("/sys/class/power_supply/BAT0/type", "Battery"),
        ("/sys/class/power_supply/BAT0/capacity", "76"),
        ("/sys/class/power_supply/BAT0/status", "Discharging"),
    ]);
    assert_eq!(
        read_linux_battery(&*io).await,
        Some(SystemStatusBattery {
            present: true,
            percent: 76.0,
            charging: false
        })
    );
}

#[tokio::test]
async fn is_null_on_a_desktop_pc() {
    let io = fake_io(&[("/sys/class/power_supply/AC/type", "Mains")]);
    assert_eq!(read_linux_battery(&*io).await, None);
}

// describe('network')

#[test]
fn splits_nmcli_terse_fields_with_escaped_colons() {
    assert_eq!(split_nmcli("*:My\\:Net:71"), ["*", "My:Net", "71"]);
}

#[test]
fn prefers_a_wired_connection() {
    assert_eq!(
        parse_nmcli(
            "wifi:connected\nethernet:connected\nloopback:connected (externally)",
            ""
        ),
        network(true, SystemStatusNetworkKind::Ethernet)
    );
}

#[test]
fn reports_the_wifi_network_in_use() {
    assert_eq!(
        parse_nmcli(
            "wifi:connected\nethernet:unavailable",
            " :Other:40\n*:Home:82"
        ),
        SystemStatusNetwork {
            ssid: Some("Home".to_string()),
            signal: Some(82.0),
            ..network(true, SystemStatusNetworkKind::Wifi)
        }
    );
}

#[test]
fn is_offline_when_only_loopback_is_up() {
    assert_eq!(
        parse_nmcli("loopback:connected (externally)\nwifi:disconnected", ""),
        network(false, SystemStatusNetworkKind::None)
    );
}

#[test]
fn reads_the_link_quality_of_proc_net_wireless() {
    let text = "Inter-| sta-|   Quality        |\n face | tus | link level noise |\n wlan0: 0000   56.  -54.  -256        0";
    assert_eq!(parse_proc_wireless(text).get("wlan0"), Some(&80.0));
}

// describe('bluetooth')

#[tokio::test]
async fn is_on_when_the_radio_is_not_blocked() {
    let io = fake_io(&[
        ("/sys/class/rfkill/rfkill0/type", "wlan"),
        ("/sys/class/rfkill/rfkill1/type", "bluetooth"),
        ("/sys/class/rfkill/rfkill1/soft", "0"),
        ("/sys/class/rfkill/rfkill1/hard", "0"),
    ]);
    assert_eq!(read_linux_bluetooth(&*io).await, bluetooth(true, true));
}

#[tokio::test]
async fn is_off_when_soft_blocked_unavailable_without_a_radio() {
    let blocked = fake_io(&[
        ("/sys/class/rfkill/rfkill1/type", "bluetooth"),
        ("/sys/class/rfkill/rfkill1/soft", "1"),
    ]);
    assert_eq!(
        read_linux_bluetooth(&*blocked).await,
        bluetooth(true, false)
    );
    assert_eq!(
        read_linux_bluetooth(&*fake_io(&[])).await,
        bluetooth(false, false)
    );
}

// describe('volume parsers')

#[test]
fn wpctl() {
    assert_eq!(parse_wpctl_volume("Volume: 0.45"), volume(45.0, false));
    assert_eq!(
        parse_wpctl_volume("Volume: 1.00 [MUTED]"),
        volume(100.0, true)
    );
    assert_eq!(parse_wpctl_volume(""), None);
}

#[test]
fn pactl() {
    assert_eq!(
        parse_pactl_volume("Volume: front-left: 29491 /  45% / -20.81 dB", "Mute: yes"),
        volume(45.0, true)
    );
}

#[test]
fn amixer() {
    assert_eq!(
        parse_amixer_volume("  Front Left: Playback 40 [61%] [-9.00dB] [off]"),
        volume(61.0, true)
    );
}

// describe('brightness')

const BACKLIGHT: &[(&str, &str)] = &[
    ("/sys/class/backlight/intel_backlight/max_brightness", "400"),
    ("/sys/class/backlight/intel_backlight/brightness", "100"),
];

#[tokio::test]
async fn reads_the_backlight_as_a_percentage() {
    assert_eq!(
        read_linux_brightness(&*fake_io(BACKLIGHT)).await,
        Some(25.0)
    );
    assert_eq!(read_linux_brightness(&*fake_io(&[])).await, None);
}

#[tokio::test]
async fn sets_it_through_logind_never_fully_black() {
    let io = fake_io_running(BACKLIGHT, |_file, _args| answer(true, ""));
    set_linux_brightness(&*io, 0.0)
        .await
        .expect("logind sets it");
    let calls = io.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].starts_with("busctl call org.freedesktop.login1 "));
    assert!(calls[0].ends_with(" backlight intel_backlight 4"));
}

#[tokio::test]
async fn falls_back_to_brightnessctl_and_says_so_when_both_refuse() {
    let io = fake_io_running(BACKLIGHT, |file, _args| answer(file == "brightnessctl", ""));
    set_linux_brightness(&*io, 50.0)
        .await
        .expect("brightnessctl sets it");
    assert_eq!(io.calls()[1], "brightnessctl -d intel_backlight set 200");
    let refused = set_linux_brightness(&*fake_io(BACKLIGHT), 50.0)
        .await
        .expect_err("both refuse");
    assert!(refused.to_string().contains("could not be changed"));
}

// describe('power')

#[test]
fn maps_power_profiles_daemon_profiles() {
    assert_eq!(
        parse_power_profile("power-saver\n"),
        Some(PowerMode::Efficiency)
    );
    assert_eq!(parse_power_profile("balanced"), Some(PowerMode::Balanced));
    assert_eq!(
        parse_power_profile("performance"),
        Some(PowerMode::Performance)
    );
    assert_eq!(parse_power_profile(""), None);
}

#[tokio::test]
async fn runs_systemctl_for_power_actions_and_powerprofilesctl_for_the_mode() {
    let io = fake_io_running(&[], |file, args| {
        let get = args.first() == Some(&"get");
        answer(
            matches!(file, "systemctl" | "powerprofilesctl"),
            if get { "performance" } else { "" },
        )
    });
    let service = service(io.clone());
    service
        .power_action(PowerAction::Sleep)
        .await
        .expect("sleep");
    service
        .power_action(PowerAction::Restart)
        .await
        .expect("restart");
    service
        .set_power_mode(PowerMode::Efficiency)
        .await
        .expect("the mode");
    let calls = io.calls();
    for call in [
        "systemctl suspend",
        "systemctl reboot",
        "powerprofilesctl set power-saver",
    ] {
        assert!(calls.iter().any(|c| c == call), "{call} in {calls:?}");
    }
    assert_eq!(
        service.status().await.power_mode,
        Some(PowerMode::Performance)
    );
}

#[tokio::test]
async fn keeps_every_field_of_a_status_when_no_tool_exists() {
    let status = service(fake_io(&[])).status().await;
    assert_eq!(status.battery, None);
    assert_eq!(
        status.network,
        network(false, SystemStatusNetworkKind::None)
    );
    assert_eq!(status.bluetooth, bluetooth(false, false));
    assert_eq!(status.volume, None);
    assert_eq!(status.brightness, None);
    assert_eq!(status.power_mode, None);
}

/// Not in the TypeScript tests: a listener that fails is logged, as the original's try/catch did.
#[tokio::test]
async fn a_failing_listener_does_not_fail_the_change_that_told_it() {
    let io = fake_io_running(&[], |file, args| {
        let get = args.first() == Some(&"get");
        answer(
            file == "powerprofilesctl",
            if get { "performance" } else { "" },
        )
    });
    let service = service(io);
    let heard = Arc::new(AtomicUsize::new(0));
    let count = heard.clone();
    service.start(
        Arc::new(move |_status| {
            count.fetch_add(1, Ordering::SeqCst);
            panic!("the listener fails");
        }),
        None,
    );
    service
        .set_power_mode(PowerMode::Performance)
        .await
        .expect("the mode");
    assert!(heard.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        service.status().await.power_mode,
        Some(PowerMode::Performance)
    );
    service.stop();
}

/// Not in the TypeScript tests: the PORT-NOTE of `read_number` (a card without a load reading is skipped).
#[tokio::test]
async fn reports_no_gpu_load_for_a_card_that_does_not_say_and_goes_on_to_the_next() {
    let none = service(fake_io(&[("/sys/class/drm/card0/device/vendor", "0x10de")]));
    assert_eq!(none.perf().await.gpu_percent, None);
    let second = service(fake_io(&[
        ("/sys/class/drm/card0/device/vendor", "0x10de"),
        ("/sys/class/drm/card1/device/gpu_busy_percent", "37"),
    ]));
    assert_eq!(second.perf().await.gpu_percent, Some(37.0));
}
