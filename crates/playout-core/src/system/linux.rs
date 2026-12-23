// The system bar and quick panel on Linux (the Windows side is status.rs, through PowerShell). Everything is read
// from sysfs/procfs where the kernel has it and from the desktop's own command line tools otherwise; each tool is
// optional, so a field whose tool is missing stays null/unavailable instead of failing the whole status.
//   battery     /sys/class/power_supply/BAT*
//   network     nmcli (NetworkManager), else /sys/class/net + /proc/net/wireless
//   Bluetooth   /sys/class/rfkill (type bluetooth)
//   volume      wpctl (PipeWire), else pactl (PulseAudio), else amixer (ALSA)
//   brightness  /sys/class/backlight, set through logind (no root needed), else brightnessctl
//   power mode  powerprofilesctl (power-profiles-daemon)
//   power       systemctl suspend / hibernate / reboot / poweroff

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt, Shared};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    PerfSample, PowerAction, PowerMode, SystemStatus, SystemStatusBattery, SystemStatusBluetooth,
    SystemStatusNetwork, SystemStatusNetworkKind, SystemStatusVolume, WindowsSettingsPage,
};
use regex::Regex;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use super::network::OFFLINE;
use super::perf::{
    cpu_percent_between, js_round, memory_bytes, now_iso, now_ms, sample_cpu_times, CpuTimes,
};
use super::power::MachinePowerAction;
use super::powershell::{exec_file, EXEC_FILE_MAX_BUFFER};
use super::types::{StatusListener, SystemService, SystemServiceBackend};
use super::volume::clamp_percent;
use crate::emulator_setup::presets::keys::js_number;
use crate::logger::Logger;
use crate::util::text::js_trim;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandResult {
    pub ok: bool,
    pub stdout: String,
}

/// What the service reads and runs. Paths are always POSIX paths (sysfs, procfs), also when the unit tests run on
/// Windows.
///
/// PORT-NOTE: TS merged a `Partial<LinuxSystemIo>` over its default object. Here every method has the default
/// behaviour as its body: a test overrides what it fakes, [`DefaultLinuxSystemIo`] overrides nothing.
#[async_trait]
pub trait LinuxSystemIo: Send + Sync {
    /// Run a tool and answer (never fail) with its output; `ok` is false when it is missing or failed.
    /// `timeout_ms`: default 4 s.
    async fn run(&self, file: &str, args: &[&str], timeout_ms: Option<u64>) -> CommandResult {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        let timeout_ms = timeout_ms.unwrap_or(4_000);
        let result = exec_file(file, &args, timeout_ms, EXEC_FILE_MAX_BUFFER).await;
        CommandResult {
            ok: result.error.is_none(),
            stdout: result.stdout,
        }
    }

    /// A file's text without the white space around it; `None` when it cannot be read.
    async fn read_text(&self, path: &str) -> Option<String> {
        let bytes = tokio::fs::read(path).await.ok()?;
        Some(js_trim(&String::from_utf8_lossy(&bytes)).to_string())
    }

    /// The names in a folder, sorted (as Node's readdir gives them); empty when it cannot be read.
    async fn read_dir(&self, path: &str) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(mut dir) = tokio::fs::read_dir(path).await {
            while let Ok(Some(entry)) = dir.next_entry().await {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        names.sort();
        names
    }
}

/// The real [`LinuxSystemIo`].
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultLinuxSystemIo;

impl LinuxSystemIo for DefaultLinuxSystemIo {}

/// The number a sysfs file holds; `None` when it is missing or holds none.
///
/// PORT-NOTE: TS read `Number(null)`, 0, for a missing file, although each caller checks for a missing number: a
/// graphics card without gpu_busy_percent (NVIDIA, Intel) showed 0 % load for good and hid the next card, and a
/// battery without a capacity file showed 0 %. A missing file is no number here, which those checks then see.
async fn read_number(io: &dyn LinuxSystemIo, path: &str) -> Option<f64> {
    let number = js_number(&io.read_text(path).await?);
    number.is_finite().then_some(number)
}

// ---------------------------------------------------------------------------
// Battery
// ---------------------------------------------------------------------------

pub async fn read_linux_battery(io: &dyn LinuxSystemIo) -> Option<SystemStatusBattery> {
    let base = "/sys/class/power_supply";
    for name in io.read_dir(base).await {
        let kind = io.read_text(&format!("{base}/{name}/type")).await;
        if kind.as_deref() != Some("Battery") {
            continue;
        }
        // A wireless mouse or controller also reports a battery: only the system's own counts.
        let scope = io.read_text(&format!("{base}/{name}/scope")).await;
        if scope.is_some_and(|scope| scope.to_lowercase() == "device") {
            continue;
        }
        let Some(capacity) = read_number(io, &format!("{base}/{name}/capacity")).await else {
            continue;
        };
        let status = io
            .read_text(&format!("{base}/{name}/status"))
            .await
            .unwrap_or_default()
            .to_lowercase();
        return Some(SystemStatusBattery {
            present: true,
            percent: clamp_percent(capacity),
            charging: matches!(status.as_str(), "charging" | "full" | "not charging"),
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------

/// Connected, wired as far as the system bar is concerned.
fn ethernet() -> SystemStatusNetwork {
    SystemStatusNetwork {
        connected: true,
        kind: SystemStatusNetworkKind::Ethernet,
        ssid: None,
        signal: None,
    }
}

/// nmcli's terse output escapes ':' and '\' inside a field with a backslash.
pub fn split_nmcli(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            // A backslash that ends the line stands for itself.
            '\\' => current.push(chars.next().unwrap_or('\\')),
            ':' => fields.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    fields.push(current);
    fields
}

/// `nmcli -t -f TYPE,STATE device` plus `nmcli -t -f IN-USE,SSID,SIGNAL device wifi`.
pub fn parse_nmcli(devices: &str, wifi: &str) -> SystemStatusNetwork {
    let connected: Vec<String> = devices
        .lines()
        .map(split_nmcli)
        .filter(|f| f.len() >= 2 && f[1] == "connected")
        .filter_map(|f| f.into_iter().next())
        .collect();
    let has = |kind: &str| connected.iter().any(|t| t == kind);
    if has("ethernet") {
        return ethernet();
    }
    if has("wifi") {
        let in_use = wifi.lines().map(split_nmcli).find(|f| f[0] == "*");
        let field = |index: usize| in_use.as_ref().and_then(|f| f.get(index));
        return SystemStatusNetwork {
            connected: true,
            kind: SystemStatusNetworkKind::Wifi,
            ssid: field(1).filter(|ssid| !ssid.is_empty()).cloned(),
            signal: field(2)
                .map(|signal| js_number(signal))
                .filter(|signal| signal.is_finite())
                .map(clamp_percent),
        };
    }
    // A VPN, a bridge or a phone tether still means "online".
    if connected.iter().any(|t| t != "loopback") {
        return ethernet();
    }
    OFFLINE
}

static WIRELESS_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*([^\s:]+):\s+\S+\s+([0-9]+(?:\.[0-9]*)?)").expect("static regex")
});

/// /proc/net/wireless: the link quality (out of 70) of each wireless interface.
pub fn parse_proc_wireless(text: &str) -> IndexMap<String, f64> {
    text.lines()
        .filter_map(|line| WIRELESS_LINE.captures(line))
        .map(|m| {
            let quality = js_number(&m[2]) / 70.0 * 100.0;
            (m[1].to_string(), clamp_percent(quality))
        })
        .collect()
}

async fn read_network_from_sysfs(io: &dyn LinuxSystemIo) -> SystemStatusNetwork {
    let base = "/sys/class/net";
    let mut wired = false;
    let mut wifi: Option<String> = None;
    for name in io.read_dir(base).await {
        if name == "lo" {
            continue;
        }
        let state = io.read_text(&format!("{base}/{name}/operstate")).await;
        if state.as_deref() != Some("up") {
            continue;
        }
        // Virtual interfaces (docker0, veth…) have no backing device.
        let device = io.read_dir(&format!("{base}/{name}/device")).await;
        if device.is_empty() {
            continue;
        }
        let wireless = io.read_dir(&format!("{base}/{name}/wireless")).await;
        if !wireless.is_empty() || name.starts_with("wl") {
            wifi = Some(name);
        } else {
            wired = true;
        }
    }
    if wired {
        return ethernet();
    }
    let Some(wifi) = wifi else {
        return OFFLINE;
    };
    let wireless = io.read_text("/proc/net/wireless").await.unwrap_or_default();
    SystemStatusNetwork {
        connected: true,
        kind: SystemStatusNetworkKind::Wifi,
        ssid: None,
        signal: parse_proc_wireless(&wireless).get(&wifi).copied(),
    }
}

pub async fn read_linux_network(io: &dyn LinuxSystemIo) -> SystemStatusNetwork {
    let devices = io
        .run("nmcli", &["-t", "-f", "TYPE,STATE", "device"], None)
        .await;
    if !devices.ok {
        return read_network_from_sysfs(io).await;
    }
    let on_wifi = devices
        .stdout
        .lines()
        .any(|line| line.starts_with("wifi:connected"));
    let wifi = if on_wifi {
        let args = [
            "-t",
            "-f",
            "IN-USE,SSID,SIGNAL",
            "device",
            "wifi",
            "list",
            "--rescan",
            "no",
        ];
        io.run("nmcli", &args, None).await
    } else {
        CommandResult::default()
    };
    parse_nmcli(&devices.stdout, &wifi.stdout)
}

// ---------------------------------------------------------------------------
// Bluetooth
// ---------------------------------------------------------------------------

pub async fn read_linux_bluetooth(io: &dyn LinuxSystemIo) -> SystemStatusBluetooth {
    let base = "/sys/class/rfkill";
    let mut status = SystemStatusBluetooth {
        available: false,
        on: false,
    };
    for name in io.read_dir(base).await {
        let kind = io.read_text(&format!("{base}/{name}/type")).await;
        if kind.as_deref() != Some("bluetooth") {
            continue;
        }
        status.available = true;
        let soft = io.read_text(&format!("{base}/{name}/soft")).await;
        let hard = io.read_text(&format!("{base}/{name}/hard")).await;
        if soft.as_deref() == Some("0") && hard.as_deref() != Some("1") {
            status.on = true;
        }
    }
    status
}

// ---------------------------------------------------------------------------
// Volume
// ---------------------------------------------------------------------------

type Volume = SystemStatusVolume;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

static WPCTL_VOLUME: LazyLock<Regex> = LazyLock::new(|| re(r"Volume:\s*([0-9.]+)"));
static WPCTL_MUTED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\[MUTED\]"));
static PACTL_VOLUME: LazyLock<Regex> = LazyLock::new(|| re(r"([0-9]+)%"));
static PACTL_MUTED: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)Mute:\s*yes"));
static AMIXER_VOLUME: LazyLock<Regex> = LazyLock::new(|| re(r"\[([0-9]+)%\](?:.*\[(on|off)\])?"));

/// `wpctl get-volume @DEFAULT_AUDIO_SINK@` -> "Volume: 0.45 [MUTED]".
pub fn parse_wpctl_volume(text: &str) -> Option<Volume> {
    let m = WPCTL_VOLUME.captures(text)?;
    Some(Volume {
        level: clamp_percent(js_number(&m[1]) * 100.0),
        muted: WPCTL_MUTED.is_match(text),
    })
}

/// `pactl get-sink-volume` -> "Volume: front-left: 29491 /  45% / ..."; `get-sink-mute` -> "Mute: yes".
pub fn parse_pactl_volume(volume: &str, mute: &str) -> Option<Volume> {
    let m = PACTL_VOLUME.captures(volume)?;
    Some(Volume {
        level: clamp_percent(js_number(&m[1])),
        muted: PACTL_MUTED.is_match(mute),
    })
}

/// `amixer get Master` -> "Front Left: Playback 40 [61%] [on]".
pub fn parse_amixer_volume(text: &str) -> Option<Volume> {
    let m = AMIXER_VOLUME.captures(text)?;
    Some(Volume {
        level: clamp_percent(js_number(&m[1])),
        muted: m.get(2).is_some_and(|state| state.as_str() == "off"),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioBackend {
    Wpctl,
    Pactl,
    Amixer,
    None,
}

/// The mixer: whichever tool answered first is used from then on.
struct LinuxVolume {
    io: Arc<dyn LinuxSystemIo>,
    backend: Mutex<Option<AudioBackend>>,
}

fn create_volume(io: Arc<dyn LinuxSystemIo>) -> LinuxVolume {
    LinuxVolume {
        io,
        backend: Mutex::new(None),
    }
}

const NO_MIXER: &str = "No audio mixer found (wpctl, pactl or amixer)";

impl LinuxVolume {
    fn may_use(&self, backend: AudioBackend) -> bool {
        self.backend.lock().is_none_or(|used| used == backend)
    }

    async fn ask(&self, backend: AudioBackend) -> Option<Volume> {
        let io = &self.io;
        match backend {
            AudioBackend::Wpctl => {
                let args = ["get-volume", "@DEFAULT_AUDIO_SINK@"];
                let r = io.run("wpctl", &args, None).await;
                r.ok.then(|| parse_wpctl_volume(&r.stdout)).flatten()
            }
            AudioBackend::Pactl => {
                let args = ["get-sink-volume", "@DEFAULT_SINK@"];
                let r = io.run("pactl", &args, None).await;
                if !r.ok {
                    return None;
                }
                let args = ["get-sink-mute", "@DEFAULT_SINK@"];
                let m = io.run("pactl", &args, None).await;
                parse_pactl_volume(&r.stdout, &m.stdout)
            }
            AudioBackend::Amixer => {
                let r = io.run("amixer", &["get", "Master"], None).await;
                r.ok.then(|| parse_amixer_volume(&r.stdout)).flatten()
            }
            AudioBackend::None => None,
        }
    }

    async fn read(&self) -> Option<Volume> {
        for backend in [
            AudioBackend::Wpctl,
            AudioBackend::Pactl,
            AudioBackend::Amixer,
        ] {
            if !self.may_use(backend) {
                continue;
            }
            if let Some(volume) = self.ask(backend).await {
                *self.backend.lock() = Some(backend);
                return Some(volume);
            }
        }
        self.backend.lock().get_or_insert(AudioBackend::None);
        None
    }

    async fn ensure_backend(&self) -> AudioBackend {
        let known = *self.backend.lock();
        if let Some(backend) = known {
            return backend;
        }
        self.read().await;
        let found = *self.backend.lock();
        found.unwrap_or(AudioBackend::None)
    }

    async fn set(&self, level: f64) -> anyhow::Result<()> {
        let percent = clamp_percent(level);
        let text = format!("{percent}%");
        match self.ensure_backend().await {
            AudioBackend::Wpctl => {
                let level = format!("{:.2}", percent / 100.0);
                let args = ["set-volume", "@DEFAULT_AUDIO_SINK@", &level];
                self.io.run("wpctl", &args, None).await
            }
            AudioBackend::Pactl => {
                let args = ["set-sink-volume", "@DEFAULT_SINK@", &text];
                self.io.run("pactl", &args, None).await
            }
            AudioBackend::Amixer => self.io.run("amixer", &["set", "Master", &text], None).await,
            AudioBackend::None => anyhow::bail!(NO_MIXER),
        };
        Ok(())
    }

    async fn mute(&self, muted: bool) -> anyhow::Result<()> {
        let flag = if muted { "1" } else { "0" };
        match self.ensure_backend().await {
            AudioBackend::Wpctl => {
                let args = ["set-mute", "@DEFAULT_AUDIO_SINK@", flag];
                self.io.run("wpctl", &args, None).await
            }
            AudioBackend::Pactl => {
                let args = ["set-sink-mute", "@DEFAULT_SINK@", flag];
                self.io.run("pactl", &args, None).await
            }
            AudioBackend::Amixer => {
                let word = if muted { "mute" } else { "unmute" };
                self.io.run("amixer", &["set", "Master", word], None).await
            }
            AudioBackend::None => anyhow::bail!(NO_MIXER),
        };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Brightness
// ---------------------------------------------------------------------------

struct Backlight {
    name: String,
    current: f64,
    max: f64,
}

async fn read_backlight(io: &dyn LinuxSystemIo) -> Option<Backlight> {
    let base = "/sys/class/backlight";
    for name in io.read_dir(base).await {
        let max = read_number(io, &format!("{base}/{name}/max_brightness")).await;
        let current = read_number(io, &format!("{base}/{name}/brightness")).await;
        if let (Some(max), Some(current)) = (max, current) {
            if max > 0.0 {
                return Some(Backlight { name, current, max });
            }
        }
    }
    None
}

pub async fn read_linux_brightness(io: &dyn LinuxSystemIo) -> Option<f64> {
    let b = read_backlight(io).await?;
    Some(clamp_percent(b.current / b.max * 100.0))
}

pub async fn set_linux_brightness(io: &dyn LinuxSystemIo, percent: f64) -> anyhow::Result<()> {
    let Some(b) = read_backlight(io).await else {
        anyhow::bail!("This display has no brightness control");
    };
    // Never fully black: 1 % of the range at least.
    let wanted = js_round(clamp_percent(percent) / 100.0 * b.max);
    let value = (b.max / 100.0).ceil().max(wanted).to_string();
    // logind lets the active session set its own backlight without root.
    let args = [
        "call",
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.login1.Session",
        "SetBrightness",
        "ssu",
        "backlight",
        &b.name,
        &value,
    ];
    if io.run("busctl", &args, None).await.ok {
        return Ok(());
    }
    let ctl = io
        .run("brightnessctl", &["-d", &b.name, "set", &value], None)
        .await;
    if !ctl.ok {
        anyhow::bail!("Brightness could not be changed (logind and brightnessctl both refused)");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Power mode and power actions
// ---------------------------------------------------------------------------

const fn profile_of(mode: PowerMode) -> &'static str {
    match mode {
        PowerMode::Efficiency => "power-saver",
        PowerMode::Balanced => "balanced",
        PowerMode::Performance => "performance",
    }
}

pub fn parse_power_profile(text: &str) -> Option<PowerMode> {
    match js_trim(text) {
        "power-saver" => Some(PowerMode::Efficiency),
        "balanced" => Some(PowerMode::Balanced),
        "performance" => Some(PowerMode::Performance),
        _ => None,
    }
}

pub async fn read_linux_power_mode(io: &dyn LinuxSystemIo) -> Option<PowerMode> {
    let r = io.run("powerprofilesctl", &["get"], None).await;
    if r.ok {
        parse_power_profile(&r.stdout)
    } else {
        None
    }
}

const fn systemctl_verb(action: MachinePowerAction) -> &'static str {
    match action {
        MachinePowerAction::Sleep => "suspend",
        MachinePowerAction::Hibernate => "hibernate",
        MachinePowerAction::Restart => "reboot",
        MachinePowerAction::Shutdown => "poweroff",
    }
}

// ---------------------------------------------------------------------------
// GPU load (AMD exposes it in sysfs)
// ---------------------------------------------------------------------------

/// `card0`, not `card0-HDMI-A-1` or `renderD128`.
fn is_card(name: &str) -> bool {
    name.strip_prefix("card")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

async fn read_gpu_percent(io: &dyn LinuxSystemIo) -> Option<f64> {
    for card in io.read_dir("/sys/class/drm").await {
        if !is_card(&card) {
            continue;
        }
        let path = format!("/sys/class/drm/{card}/device/gpu_busy_percent");
        if let Some(busy) = read_number(io, &path).await {
            return Some(clamp_percent(busy));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Service
// ---------------------------------------------------------------------------

pub struct LinuxSystemOptions {
    pub log: Logger,
    /// Default [`DefaultLinuxSystemIo`].
    pub io: Option<Arc<dyn LinuxSystemIo>>,
    /// How long a status() result stays fresh (default 5 s).
    pub cache_ms: Option<i64>,
    /// Interval of the slow probes (Bluetooth, brightness, power mode) while polling (default 60 s).
    pub slow_interval_ms: Option<i64>,
}

const DEFAULT_POLL_MS: u64 = 15_000;

fn initial_status() -> SystemStatus {
    SystemStatus {
        battery: None,
        network: OFFLINE,
        bluetooth: SystemStatusBluetooth {
            available: false,
            on: false,
        },
        volume: None,
        brightness: None,
        power_mode: None,
        updated_at: "1970-01-01T00:00:00.000Z".to_string(),
    }
}

/// A refresh under way, shared by everyone who asked meanwhile; `None` when it broke off.
type Refresh = Shared<BoxFuture<'static, Option<SystemStatus>>>;

struct LinuxState {
    current: SystemStatus,
    last_full_at: i64,
    last_slow_at: i64,
    in_flight: Option<Refresh>,
    timer: Option<JoinHandle<()>>,
    listener: Option<StatusListener>,
    last_cpu: CpuTimes,
}

struct Inner {
    log: Logger,
    io: Arc<dyn LinuxSystemIo>,
    cache_ms: i64,
    slow_interval_ms: i64,
    volume: LinuxVolume,
    /// The runtime the service was made on: the window's events start and stop the poll from their own thread.
    runtime: Option<Handle>,
    state: Mutex<LinuxState>,
}

/// Marks the refresh as over, however it ends.
struct RefreshDone(Arc<Inner>);

impl Drop for RefreshDone {
    fn drop(&mut self) {
        self.0.state.lock().in_flight = None;
    }
}

// PORT-NOTE: TS ran each probe through a `probe()` that kept the previous value when it threw. No reader here can
// fail (a missing tool or file is a missing value), so there is nothing to catch and the readers are called directly.
impl Inner {
    fn current(&self) -> SystemStatus {
        self.state.lock().current.clone()
    }

    fn publish(&self, patch: impl FnOnce(&mut SystemStatus)) -> SystemStatus {
        let (status, listener) = {
            let mut state = self.state.lock();
            patch(&mut state.current);
            state.current.updated_at = now_iso();
            (state.current.clone(), state.listener.clone())
        };
        // Outside the lock: the listener may ask for the status itself. One that fails stops nothing else.
        if let Some(listener) = listener {
            let given = status.clone();
            if let Err(panic) = crate::main_process::catch_panic(|| listener(given)) {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("panic");
                self.log
                    .error(format!("system status listener failed: {message}"));
            }
        }
        status
    }

    async fn probe_and_publish(&self, include_slow: bool) -> SystemStatus {
        let io = &*self.io;
        let (battery, network, volume) = tokio::join!(
            read_linux_battery(io),
            read_linux_network(io),
            self.volume.read()
        );
        let slow = if include_slow {
            let slow = tokio::join!(
                read_linux_bluetooth(io),
                read_linux_brightness(io),
                read_linux_power_mode(io)
            );
            let now = now_ms();
            let mut state = self.state.lock();
            state.last_slow_at = now;
            state.last_full_at = now;
            Some(slow)
        } else {
            None
        };
        self.publish(|status| {
            status.battery = battery;
            status.network = network;
            status.volume = volume;
            if let Some((bluetooth, brightness, power_mode)) = slow {
                status.bluetooth = bluetooth;
                status.brightness = brightness;
                status.power_mode = power_mode;
            }
        })
    }

    /// Refresh, or join the refresh under way. Runs to its end whether or not the answer is awaited.
    fn refresh(self: &Arc<Self>, include_slow: bool) -> Refresh {
        let mut state = self.state.lock();
        if let Some(refresh) = &state.in_flight {
            return refresh.clone();
        }
        let inner = self.clone();
        // It cannot end before `in_flight` is set below: it needs the lock held here to say so.
        let task = crate::main_process::spawn_awaited(async move {
            let done = RefreshDone(inner);
            done.0.probe_and_publish(include_slow).await
        });
        let refresh = async move { task.await.ok() }.boxed().shared();
        state.in_flight = Some(refresh.clone());
        refresh
    }
}

/// The Linux [`SystemServiceBackend`].
struct LinuxSystem(Arc<Inner>);

pub fn create_linux_system_service(options: LinuxSystemOptions) -> SystemService {
    let io = options.io.unwrap_or_else(|| Arc::new(DefaultLinuxSystemIo));
    SystemService::new(Arc::new(LinuxSystem(Arc::new(Inner {
        log: options.log,
        cache_ms: options.cache_ms.unwrap_or(5_000),
        slow_interval_ms: options.slow_interval_ms.unwrap_or(60_000),
        volume: create_volume(io.clone()),
        io,
        runtime: Handle::try_current().ok(),
        state: Mutex::new(LinuxState {
            current: initial_status(),
            last_full_at: 0,
            last_slow_at: 0,
            in_flight: None,
            timer: None,
            listener: None,
            last_cpu: sample_cpu_times(),
        }),
    }))))
}

static MEM_AVAILABLE: LazyLock<Regex> = LazyLock::new(|| re(r"MemAvailable:\s+([0-9]+)\s+kB"));

#[async_trait]
impl SystemServiceBackend for LinuxSystem {
    async fn status(&self) -> SystemStatus {
        let inner = &self.0;
        {
            let state = inner.state.lock();
            if now_ms() - state.last_full_at < inner.cache_ms {
                return state.current.clone();
            }
        }
        let refresh = inner.refresh(true);
        match refresh.await {
            Some(status) => status,
            None => {
                inner
                    .log
                    .error("system status failed: the refresh broke off");
                inner.current()
            }
        }
    }

    fn start(&self, on_status: StatusListener, interval_ms: Option<u64>) {
        let inner = &self.0;
        let period = Duration::from_millis(interval_ms.unwrap_or(DEFAULT_POLL_MS).max(1_000));
        let weak = Arc::downgrade(inner);
        let poll = async move {
            let mut ticks = tokio::time::interval(period);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                // The first tick comes at once.
                ticks.tick().await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let last_slow_at = inner.state.lock().last_slow_at;
                // Not awaited: a slow tool must not hold the next tick back (which joins it).
                drop(inner.refresh(now_ms() - last_slow_at >= inner.slow_interval_ms));
            }
        };
        let runtime = Handle::try_current().ok().or(inner.runtime.clone());
        if runtime.is_none() {
            inner
                .log
                .error("system status poll failed: there is no async runtime");
        }
        // The listener is in place before the poll starts: its first tick, on another thread, waits for this lock.
        let mut state = inner.state.lock();
        if let Some(before) = state.timer.take() {
            before.abort();
        }
        state.listener = Some(on_status);
        state.timer = runtime.map(|runtime| runtime.spawn(poll));
    }

    fn stop(&self) {
        let mut state = self.0.state.lock();
        if let Some(timer) = state.timer.take() {
            timer.abort();
        }
        state.listener = None;
    }

    async fn set_volume(&self, level: f64) -> anyhow::Result<()> {
        self.0.volume.set(level).await?;
        let volume = self.0.volume.read().await;
        self.0.publish(|status| status.volume = volume);
        Ok(())
    }

    async fn set_muted(&self, muted: bool) -> anyhow::Result<()> {
        self.0.volume.mute(muted).await?;
        let volume = self.0.volume.read().await;
        self.0.publish(|status| status.volume = volume);
        Ok(())
    }

    async fn set_brightness(&self, percent: f64) -> anyhow::Result<()> {
        set_linux_brightness(&*self.0.io, percent).await?;
        let brightness = read_linux_brightness(&*self.0.io).await;
        self.0.publish(|status| status.brightness = brightness);
        Ok(())
    }

    async fn set_power_mode(&self, mode: PowerMode) -> anyhow::Result<()> {
        let args = ["set", profile_of(mode)];
        let r = self.0.io.run("powerprofilesctl", &args, None).await;
        if !r.ok {
            anyhow::bail!("Power profiles are not available (power-profiles-daemon)");
        }
        let power_mode = read_linux_power_mode(&*self.0.io).await;
        self.0.publish(|status| status.power_mode = power_mode);
        Ok(())
    }

    async fn power_action(&self, action: PowerAction) -> anyhow::Result<()> {
        let action = MachinePowerAction::try_from(action)?;
        self.0
            .log
            .info(format!("power action: {}", action.as_str()));
        let verb = systemctl_verb(action);
        let r = self.0.io.run("systemctl", &[verb], Some(15_000)).await;
        if !r.ok {
            anyhow::bail!("systemctl {verb} failed");
        }
        Ok(())
    }

    async fn open_windows_settings(&self, _page: WindowsSettingsPage) -> anyhow::Result<()> {
        // The Linux build shows no settings shortcuts (HostCaps.osSettings): desktops differ too much.
        Ok(())
    }

    async fn perf(&self) -> PerfSample {
        let inner = &self.0;
        let now = sample_cpu_times();
        let before = std::mem::replace(&mut inner.state.lock().last_cpu, now);
        let cpu_percent = cpu_percent_between(before, now);
        // MemAvailable, not MemFree: the page cache is given back on demand and is not "used" memory.
        let meminfo = inner
            .io
            .read_text("/proc/meminfo")
            .await
            .unwrap_or_default();
        let (total_bytes, free_bytes) = memory_bytes();
        let total_mb = js_round(total_bytes / 1_048_576.0);
        let free_mb = match MEM_AVAILABLE.captures(&meminfo) {
            Some(available) => js_round(js_number(&available[1]) / 1024.0),
            None => js_round(free_bytes / 1_048_576.0),
        };
        PerfSample {
            cpu_percent,
            memory_used_mb: Some((total_mb - free_mb).max(0.0)),
            memory_total_mb: Some(total_mb),
            gpu_percent: read_gpu_percent(&*inner.io).await,
            updated_at: now_iso(),
        }
    }
}
