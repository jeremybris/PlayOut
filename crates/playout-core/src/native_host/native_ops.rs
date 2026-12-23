//! Window, display and media calls for the overlay (docs/home-overlay.md), through one dedicated PowerShell worker
//! that compiles the PlayOutNative class (native_cs.rs) once. All rectangles are physical pixels; the host's screen
//! API converts them (`WindowHost::screen_to_dip_rect`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use parking_lot::Mutex;
use playout_shared::overlay::{DisplayMode, MediaAction, MediaSession, MediaSessionStatus};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::native_cs::{media_control_script, MEDIA_SESSION_SCRIPT, NATIVE_INIT};
use crate::host::Bounds;
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::performance::memory::trim_cs::{
    parse_elapsed_ms, parse_trim_counts, TrimCounts, TRIM_CS_MAX_PIDS,
};
use crate::rtss::memory::RtssSnapshot;
use crate::system::ps_worker::{
    create_ps_worker, PsRunOptions, PsRunner, PsWorker, PsWorkerOptions,
};

pub use crate::rtss::memory::parse_rtss_snapshot;

/// Number.MAX_SAFE_INTEGER: what `Number.isSafeInteger` let through.
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// A rectangle in physical pixels.
// PORT-NOTE: whole pixels (the C# writes a RECT's ints); the TypeScript type was `number`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl From<Rect> for Bounds {
    fn from(r: Rect) -> Self {
        Bounds {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

impl From<Bounds> for Rect {
    fn from(b: Bounds) -> Self {
        Rect {
            x: b.x,
            y: b.y,
            width: b.width,
            height: b.height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    /// GDI device name, e.g. \\.\DISPLAY1 (what display_modes and set_display_mode take).
    pub device: String,
    pub rect: Rect,
    pub work_area: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForegroundWindow {
    /// The window handle as a decimal string (what focus and restore take).
    pub hwnd: String,
    pub pid: i64,
    /// Full path of the program when readable; only its file name for protected processes; '' when unknown.
    pub exe: String,
    pub title: String,
    pub rect: Rect,
    pub monitor: Option<MonitorInfo>,
    /// The window covers its whole monitor (borderless or exclusive full screen).
    pub fullscreen: bool,
    /// Windows reports a Direct3D exclusive full-screen app (it minimizes when it loses the foreground).
    pub exclusive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayModes {
    pub current: DisplayMode,
    pub modes: Vec<DisplayMode>,
}

/// What set_display_mode answers (code: DISP_CHANGE_*, 0 = success).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDisplayModeResult {
    pub ok: bool,
    pub code: i64,
}

#[async_trait]
pub trait NativeOps: Send + Sync {
    /// The foreground window; `None` when there is none or it could not be read. Never fails.
    async fn foreground(&self) -> Option<ForegroundWindow>;
    /// Bring a window to the foreground; true when it is the foreground afterwards.
    async fn focus(&self, hwnd: &str) -> bool;
    /// Give a saved window (the game) the foreground back, restoring it if minimized.
    async fn restore(&self, hwnd: &str);
    async fn display_modes(&self, device: &str) -> Result<DisplayModes>;
    /// Change and persist a monitor's mode, after Windows confirmed it can (code: DISP_CHANGE_*, 0 = success).
    async fn set_display_mode(
        &self,
        device: &str,
        mode: &DisplayMode,
    ) -> Result<SetDisplayModeResult>;
    async fn media_session(&self) -> Option<MediaSession>;
    async fn media_control(&self, action: MediaAction);
    /// Pause (suspend) or resume a process. A resume passes the start time the pause reported, so a process that
    /// ended and whose PID was reused is left alone ('gone').
    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult;
    /// RivaTuner Statistics Server's shared memory, read-only; `None` when RTSS is not running. Never fails.
    async fn rtss_snapshot(&self) -> Option<RtssSnapshot>;
    /// Write text into the RTSS OSD slot of `owner` (claimed when needed), or with text `None` clear and free it.
    /// owner: /^[\w .-]{1,31}$/. Text above OSD_TEXT_MAX characters is cut. Never fails.
    async fn rtss_osd(&self, owner: &str, text: Option<&str>) -> OsdResult;
    /// Ask every app RTSS has hooked to reload its profile (what RTSSHooks64.dll UpdateProfiles does); entries
    /// flagged.
    async fn rtss_request_profile_update(&self) -> i64;
    /// Windows HDR for a monitor (\\.\DISPLAYn); `None` when unreadable. Never fails.
    async fn hdr_state(&self, device: &str) -> Option<HdrState>;
    /// Trim the working sets of these processes with this user's own rights (performance/memory, the tier without
    /// the power helper). The C# refuses protected programs again by their image path, and every process created at
    /// or after `created_before` (Unix milliseconds: when the process list the pids come from was read), so a reused
    /// process id is never trimmed; `shell` lets explorer.exe through. Fails when the list is not one (see
    /// is_trim_pid_list), `created_before` is not a time, or the worker failed.
    async fn trim_working_sets(
        &self,
        pids: &[i64],
        shell: bool,
        created_before: i64,
    ) -> Result<TrimCounts>;
    fn dispose(&self);
}

/// A pid list the trim takes: whole numbers above 4, at most TRIM_CS_MAX_PIDS (they reach the script as literals).
pub fn is_trim_pid_list(pids: &[i64]) -> bool {
    pids.len() <= TRIM_CS_MAX_PIDS as usize && pids.iter().all(|&p| p > 4 && p <= 0x7fff_ffff)
}

/// One answer of PlayOutMemory.Trim; fails when it is not one (the class did not compile).
pub fn parse_trim_result(raw: &Value) -> Result<TrimCounts> {
    let value = decode(raw);
    if !value.is_object() || !value.get("trimmed").is_some_and(Value::is_number) {
        bail!(t_main("mainApp.memory.noWindowsAnswer", None));
    }
    let mut counts = parse_trim_counts(&value);
    if let Some(ms) = parse_elapsed_ms(value.get("ms").unwrap_or(&Value::Null)) {
        counts.ms = Some(ms);
    }
    Ok(counts)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OsdResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<i64>,
    /// 'missing': RTSS is not running; 'busy': its OSD lock was held; 'full': no free slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HdrState {
    /// The display can show HDR.
    pub supported: bool,
    /// Windows HDR is on for it.
    pub enabled: bool,
}

/// The longest OSD text written (szOSDEx holds 4096 bytes with its terminator).
pub const OSD_TEXT_MAX: usize = 4095;

/// /^[\w .-]{1,31}$/ (JavaScript's `\w`: ASCII letters, digits and the underscore).
fn is_osd_owner(owner: &str) -> bool {
    (1..=31).contains(&owner.len())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b' ' | b'.' | b'-'))
}

/// A whole number as JavaScript's `Number.isInteger` sees one (3 and 3.0 alike).
fn integer(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    let f = v.as_f64()?;
    (f.fract() == 0.0).then_some(f as i64)
}

/// One answer of PlayOutRtss.Osd.
pub fn parse_osd_result(raw: &Value) -> OsdResult {
    let value = decode(raw);
    let missing = || OsdResult {
        ok: false,
        slot: None,
        error: Some("missing".to_string()),
    };
    if !value.is_object() && !value.is_array() {
        return missing();
    }
    if value.get("ok") == Some(&Value::Bool(true)) {
        return OsdResult {
            ok: true,
            slot: integer(value.get("slot")).filter(|slot| *slot >= 0),
            error: None,
        };
    }
    match value.get("error").and_then(Value::as_str) {
        Some(error) if !error.is_empty() => OsdResult {
            ok: false,
            slot: None,
            error: Some(error.to_string()),
        },
        _ => missing(),
    }
}

/// One answer of PlayOutHdr.State.
pub fn parse_hdr_state(raw: &Value) -> Option<HdrState> {
    let value = decode(raw);
    let supported = value.get("supported")?.as_bool()?;
    let enabled = value.get("enabled")?.as_bool()?;
    Some(HdrState { supported, enabled })
}

/// The number of app entries PlayOutRtss.RequestProfileUpdate flagged.
pub fn parse_flagged(raw: &Value) -> i64 {
    let value = decode(raw);
    integer(value.get("flagged"))
        .filter(|n| *n > 0)
        .unwrap_or(0)
}

/// A string for a script, as base64 decoded there: no quoting can break out of it.
fn ps_text(value: &str) -> String {
    format!(
        "[System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))",
        STANDARD.encode(value.as_bytes())
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PauseResult {
    pub ok: bool,
    /// The process's start time (ms since 1601), to resume exactly this process later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<i64>,
    /// 'access': another user's or an elevated process; 'gone': it ended; else Windows' status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One answer of PlayOutNative.Pause. Fails on a string that is not JSON (as JSON.parse threw).
pub fn parse_pause_result(raw: &Value) -> Result<PauseResult> {
    let value: Cow<'_, Value> = match raw {
        Value::String(text) => Cow::Owned(serde_json::from_str::<Value>(text)?),
        other => Cow::Borrowed(other),
    };
    if !value.is_object() && !value.is_array() {
        return Ok(PauseResult {
            ok: false,
            created: None,
            error: Some("no answer".to_string()),
        });
    }
    Ok(PauseResult {
        ok: value.get("ok") == Some(&Value::Bool(true)),
        created: value
            .get("created")
            .and_then(Value::as_f64)
            .filter(|created| *created > 0.0)
            .map(|created| created as i64),
        error: value
            .get("error")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
            .map(str::to_string),
    })
}

/// `() => boolean`: asked each time the owned host has rested for `idle_ms`.
pub type KeepWarmFn = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct NativeOpsDeps {
    pub log: Logger,
    /// A runner that has already run NATIVE_INIT (tests); by default a dedicated worker is created and owned.
    pub runner: Option<Arc<dyn PsRunner>>,
    /// The owned worker's PowerShell host closes after this long unused (ps_worker.rs `idle_ms`); unset = kept. Its
    /// first call after that pays the start and the C# compile again (1-3 s).
    pub idle_ms: Option<u64>,
    /// Keep the owned host however long it rests (a game runs: the overlay, Home button and sleep must be quick).
    pub keep_warm: Option<KeepWarmFn>,
}

/// `BrowserWindow.getNativeWindowHandle()` as the decimal string the native calls take and foreground() reports: the
/// HWND is a pointer stored little-endian (8 bytes in a 64-bit process, 4 in 32-bit), but only its low 32 bits mean
/// anything (Windows shares handles with 32-bit processes and may sign-extend them). Reading those bits unsigned
/// gives the same string as the C# side, so handles can be compared as strings.
pub fn hwnd_of(handle: &[u8]) -> Result<String> {
    if let Some(low) = handle.get(0..4) {
        return Ok(u32::from_le_bytes([low[0], low[1], low[2], low[3]]).to_string());
    }
    bail!("Unexpected window handle size: {} bytes", handle.len())
}

/// Handles and device names reach the scripts as literals, so only these shapes are let through.
/// (/^[1-9]\d{0,19}$/)
pub fn is_hwnd(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=20).contains(&bytes.len())
        && (b'1'..=b'9').contains(&bytes[0])
        && bytes.iter().all(u8::is_ascii_digit)
}

/// /^\\\\\.\\DISPLAY\d{1,3}$/i
pub fn is_display_device(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("\\\\.\\") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 8 || !bytes[..7].eq_ignore_ascii_case(b"DISPLAY") {
        return false;
    }
    let digits = &bytes[7..];
    (1..=3).contains(&digits.len()) && digits.iter().all(u8::is_ascii_digit)
}

fn num(value: Option<&Value>) -> Option<f64> {
    // serde_json has no NaN or infinity, so every number is a finite one.
    value.and_then(Value::as_f64)
}

fn str_of(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The worker's result: the C# methods answer with a JSON string.
fn decode(raw: &Value) -> Cow<'_, Value> {
    match raw {
        Value::String(text) => {
            Cow::Owned(serde_json::from_str::<Value>(text).unwrap_or(Value::Null))
        }
        other => Cow::Borrowed(other),
    }
}

/// A whole pixel coordinate (see the note on [`Rect`]).
fn pixel(value: Option<&Value>) -> Option<i32> {
    let f = num(value)?;
    (f.fract() == 0.0 && f >= i32::MIN as f64 && f <= i32::MAX as f64).then_some(f as i32)
}

pub fn parse_rect(raw: &Value) -> Option<Rect> {
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    Some(Rect {
        x: pixel(raw.get("x"))?,
        y: pixel(raw.get("y"))?,
        width: pixel(raw.get("width"))?,
        height: pixel(raw.get("height"))?,
    })
}

pub fn parse_foreground(raw: &Value) -> Option<ForegroundWindow> {
    let value = decode(raw);
    if !value.is_object() && !value.is_array() {
        return None;
    }
    let hwnd = str_of(value.get("hwnd"));
    let pid = num(value.get("pid"))?;
    let rect = parse_rect(value.get("rect").unwrap_or(&Value::Null))?;
    if !is_hwnd(&hwnd) {
        return None;
    }
    let mut monitor = None;
    if let Some(m) = value
        .get("monitor")
        .filter(|m| m.is_object() || m.is_array())
    {
        let m_rect = parse_rect(m.get("rect").unwrap_or(&Value::Null));
        let work = parse_rect(m.get("workArea").unwrap_or(&Value::Null));
        let device = str_of(m.get("device"));
        if let (Some(rect), Some(work_area)) = (m_rect, work) {
            if !device.is_empty() {
                monitor = Some(MonitorInfo {
                    device,
                    rect,
                    work_area,
                });
            }
        }
    }
    Some(ForegroundWindow {
        hwnd,
        pid: pid as i64,
        exe: str_of(value.get("exe")),
        title: str_of(value.get("title")),
        rect,
        monitor,
        fullscreen: value.get("fullscreen") == Some(&Value::Bool(true)),
        exclusive: value.get("exclusive") == Some(&Value::Bool(true)),
    })
}

struct RawMode {
    width: i64,
    height: i64,
    hz: f64,
    bpp: f64,
}

fn parse_mode(raw: Option<&Value>) -> Option<RawMode> {
    let m = raw.filter(|m| m.is_object() || m.is_array())?;
    let width = num(m.get("width"))?;
    let height = num(m.get("height"))?;
    let hz = num(m.get("hz"))?;
    let bpp = num(m.get("bpp"))?;
    if width == 0.0 || height == 0.0 {
        return None;
    }
    // PORT-NOTE: DisplayMode's width and height are whole pixels here (the C# writes DEVMODE's ints), so a size
    // that is not a whole number is not a mode.
    if width.fract() != 0.0 || height.fract() != 0.0 {
        return None;
    }
    Some(RawMode {
        width: width as i64,
        height: height as i64,
        hz,
        bpp,
    })
}

/// Largest first (by pixel count, then width), then the highest refresh rate.
pub fn compare_modes(a: &DisplayMode, b: &DisplayMode) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let area = |m: &DisplayMode| i128::from(m.width) * i128::from(m.height);
    area(b)
        .cmp(&area(a))
        .then(b.width.cmp(&a.width))
        // A rate that is not a number compares as equal (a NaN from the comparator sorts as 0).
        .then(b.hz.partial_cmp(&a.hz).unwrap_or(Ordering::Equal))
}

/// The modes a monitor offers, as the overlay lists them: 32-bit colour only (the 8/16-bit ones are legacy), each
/// resolution and rate once (drivers repeat them per scaling and orientation), sorted by compare_modes. Rates of 0
/// and 1 mean "hardware default" and are dropped.
pub fn normalize_modes(raw: &Value) -> Option<DisplayModes> {
    let value = decode(raw);
    if !value.is_object() && !value.is_array() {
        return None;
    }
    let current = parse_mode(value.get("current"))?;
    let mut seen: HashSet<(i64, i64, u64)> = HashSet::new();
    let mut modes: Vec<DisplayMode> = Vec::new();
    let empty = Vec::new();
    for item in value
        .get("modes")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let Some(m) = parse_mode(Some(item)) else {
            continue;
        };
        if m.bpp != 32.0 || m.hz <= 1.0 {
            continue;
        }
        // `${width}x${height}@${hz}` as a key: one entry per size and rate.
        if !seen.insert((m.width, m.height, m.hz.to_bits())) {
            continue;
        }
        modes.push(DisplayMode {
            width: m.width,
            height: m.height,
            hz: m.hz,
        });
    }
    modes.sort_by(compare_modes);
    Some(DisplayModes {
        current: DisplayMode {
            width: current.width,
            height: current.height,
            hz: current.hz,
        },
        modes,
    })
}

/// GlobalSystemMediaTransportControlsSessionPlaybackStatus → MediaSession.status.
pub fn map_playback_status(status: &str) -> MediaSessionStatus {
    match status {
        "Playing" => MediaSessionStatus::Playing,
        "Paused" => MediaSessionStatus::Paused,
        "Stopped" | "Closed" => MediaSessionStatus::Stopped,
        _ => MediaSessionStatus::Other,
    }
}

/// /^data:image\/[\w.+-]+;base64,/
fn is_image_data_url(art: &str) -> bool {
    let Some(rest) = art.strip_prefix("data:image/") else {
        return false;
    };
    let subtype = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'+' | b'-'))
        .count();
    subtype > 0 && rest[subtype..].starts_with(";base64,")
}

pub fn parse_media_session(raw: &Value) -> Option<MediaSession> {
    if !raw.is_object() && !raw.is_array() {
        return None;
    }
    let mut session = MediaSession {
        app: str_of(raw.get("app")),
        title: str_of(raw.get("title")),
        artist: str_of(raw.get("artist")),
        album: str_of(raw.get("album")),
        status: map_playback_status(&str_of(raw.get("status"))),
        art: None,
        can_next: raw.get("canNext") == Some(&Value::Bool(true)),
        can_previous: raw.get("canPrevious") == Some(&Value::Bool(true)),
    };
    if let Some(art) = raw.get("art").and_then(Value::as_str) {
        if is_image_data_url(art) {
            session.art = Some(art.to_string());
        }
    }
    Some(session)
}

/// MediaAction → the session's Try…Async method.
pub const MEDIA_METHODS: [(MediaAction, &str); 5] = [
    (MediaAction::Toggle, "TryTogglePlayPauseAsync"),
    (MediaAction::Play, "TryPlayAsync"),
    (MediaAction::Pause, "TryPauseAsync"),
    (MediaAction::Next, "TrySkipNextAsync"),
    (MediaAction::Previous, "TrySkipPreviousAsync"),
];

/// `MEDIA_METHODS[action]`.
pub fn media_method(action: MediaAction) -> Option<&'static str> {
    MEDIA_METHODS
        .iter()
        .find(|(a, _)| *a == action)
        .map(|(_, method)| *method)
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn ps_bool(value: bool) -> &'static str {
    if value {
        "$true"
    } else {
        "$false"
    }
}

/// `text.slice(0, max)`: the first `max` UTF-16 code units (a pair cut in half becomes U+FFFD, as it did once
/// encoded as UTF-8).
fn utf16_prefix(text: &str, max: usize) -> Cow<'_, str> {
    // A string of at most `max` bytes has at most `max` code units.
    if text.len() <= max {
        return Cow::Borrowed(text);
    }
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    Cow::Owned(String::from_utf16_lossy(&units))
}

/// A display mode's number as the script takes it: whole, above 0 and below 100 000.
fn mode_int(n: f64) -> Option<i64> {
    (n.fract() == 0.0 && n > 0.0 && n < 100_000.0).then_some(n as i64)
}

/// The native host over a PowerShell worker (what [`create_native_ops`] gives).
pub struct PsNativeOps {
    log: Logger,
    runner: Arc<dyn PsRunner>,
    /// The worker this owns (none when a runner was passed in, or after dispose).
    owned: Mutex<Option<Arc<PsWorker>>>,
}

pub fn create_native_ops(deps: NativeOpsDeps) -> PsNativeOps {
    let NativeOpsDeps {
        log,
        runner,
        idle_ms,
        keep_warm,
    } = deps;
    let mut owned = None;
    let runner: Arc<dyn PsRunner> = match runner {
        Some(runner) => runner,
        None => {
            let worker = Arc::new(create_ps_worker(PsWorkerOptions {
                log: log.clone(),
                init: Some(NATIVE_INIT.to_string()),
                exe: None,
                idle_ms,
                keep_warm,
            }));
            owned = Some(worker.clone());
            worker
        }
    };
    PsNativeOps {
        log,
        runner,
        owned: Mutex::new(owned),
    }
}

impl PsNativeOps {
    async fn run(&self, script: &str, timeout_ms: u64) -> Result<Value> {
        self.runner
            .run(
                script,
                Some(PsRunOptions {
                    timeout_ms: Some(timeout_ms),
                }),
            )
            .await
    }

    async fn activate(&self, hwnd: &str) -> Result<bool> {
        if !is_hwnd(hwnd) {
            bail!("Not a window handle: {hwnd}");
        }
        Ok(self
            .run(&format!("[PlayOutNative]::Activate('{hwnd}')"), 5_000)
            .await?
            == Value::Bool(true))
    }
}

#[async_trait]
impl NativeOps for PsNativeOps {
    async fn foreground(&self) -> Option<ForegroundWindow> {
        match self.run("[PlayOutNative]::Foreground()", 5_000).await {
            Ok(raw) => parse_foreground(&raw),
            Err(err) => {
                self.log
                    .warn(format!("foreground window could not be read: {err}"));
                None
            }
        }
    }

    async fn focus(&self, hwnd: &str) -> bool {
        match self.activate(hwnd).await {
            Ok(done) => done,
            Err(err) => {
                self.log.warn(format!("focus failed: {err}"));
                false
            }
        }
    }

    async fn restore(&self, hwnd: &str) {
        match self.activate(hwnd).await {
            Ok(true) => {}
            Ok(false) => self
                .log
                .debug(format!("window {hwnd} did not take the foreground back")),
            Err(err) => self.log.warn(format!("restore failed: {err}")),
        }
    }

    async fn pause_process(&self, pid: i64, pause: bool, created: Option<i64>) -> PauseResult {
        if pid <= 4 || pid > MAX_SAFE_INTEGER {
            return PauseResult {
                ok: false,
                created: None,
                error: Some("not a process".to_string()),
            };
        }
        let ticks = created
            .filter(|c| (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(c))
            .unwrap_or(0);
        let script = format!("[PlayOutNative]::Pause({pid}, {}, {ticks})", ps_bool(pause));
        let answer = match self.run(&script, 5_000).await {
            Ok(raw) => parse_pause_result(&raw),
            Err(err) => Err(err),
        };
        match answer {
            Ok(result) => result,
            Err(err) => {
                self.log.warn(format!(
                    "{} process {pid} failed: {err}",
                    if pause { "pausing" } else { "resuming" }
                ));
                PauseResult {
                    ok: false,
                    created: None,
                    error: Some(err.to_string()),
                }
            }
        }
    }

    async fn display_modes(&self, device: &str) -> Result<DisplayModes> {
        if !is_display_device(device) {
            bail!("Not a display device: {device}");
        }
        let raw = self
            .run(
                &format!("[PlayOutNative]::DisplayModes({})", ps_quote(device)),
                10_000,
            )
            .await?;
        normalize_modes(&raw).ok_or_else(|| anyhow!("The modes of {device} could not be read"))
    }

    async fn set_display_mode(
        &self,
        device: &str,
        mode: &DisplayMode,
    ) -> Result<SetDisplayModeResult> {
        if !is_display_device(device) {
            bail!("Not a display device: {device}");
        }
        let ints: Vec<i64> = [mode.width as f64, mode.height as f64, mode.hz]
            .into_iter()
            .filter_map(mode_int)
            .collect();
        if ints.len() != 3 {
            bail!(
                "Not a display mode: {}",
                serde_json::to_string(mode).unwrap_or_default()
            );
        }
        let list = |separator: &str| {
            ints.iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(separator)
        };
        let code = self
            .run(
                &format!(
                    "[PlayOutNative]::SetDisplayMode({}, {})",
                    ps_quote(device),
                    list(", ")
                ),
                15_000,
            )
            .await?;
        let value = match &code {
            Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_f64().map(|f| f as i64))
                .unwrap_or(-999),
            _ => -999,
        };
        if value != 0 {
            self.log.warn(format!(
                "display mode {} on {device} refused (code {value})",
                list("/")
            ));
        }
        Ok(SetDisplayModeResult {
            ok: value == 0,
            code: value,
        })
    }

    async fn media_session(&self) -> Option<MediaSession> {
        match self.run(MEDIA_SESSION_SCRIPT, 8_000).await {
            Ok(raw) => parse_media_session(&raw),
            Err(err) => {
                self.log
                    .debug(format!("media session could not be read: {err}"));
                None
            }
        }
    }

    async fn media_control(&self, action: MediaAction) {
        // PORT-NOTE: the TypeScript threw `Unknown media action` for a string outside the table; MediaAction is an
        // enum here and the table names every value, so there is nothing left to refuse.
        let Some(method) = media_method(action) else {
            self.log.warn(format!(
                "media {action} failed: Unknown media action: {action}"
            ));
            return;
        };
        match self.run(&media_control_script(method), 8_000).await {
            Ok(done) => {
                if done != Value::Bool(true) {
                    self.log
                        .debug(format!("media {action}: no session, or the app refused"));
                }
            }
            Err(err) => self.log.warn(format!("media {action} failed: {err}")),
        }
    }

    async fn rtss_snapshot(&self) -> Option<RtssSnapshot> {
        match self.run("[PlayOutRtss]::Snapshot()", 3_000).await {
            Ok(raw) => parse_rtss_snapshot(&raw),
            Err(err) => {
                self.log
                    .debug(format!("RTSS shared memory could not be read: {err}"));
                None
            }
        }
    }

    async fn rtss_osd(&self, owner: &str, text: Option<&str>) -> OsdResult {
        if !is_osd_owner(owner) {
            return OsdResult {
                ok: false,
                slot: None,
                error: Some("owner".to_string()),
            };
        }
        let body = match text {
            None => "$null".to_string(),
            Some(text) => ps_text(&utf16_prefix(text, OSD_TEXT_MAX)),
        };
        match self
            .run(
                &format!("[PlayOutRtss]::Osd({}, {body})", ps_quote(owner)),
                3_000,
            )
            .await
        {
            Ok(raw) => parse_osd_result(&raw),
            Err(err) => {
                self.log
                    .debug(format!("RTSS OSD could not be written: {err}"));
                OsdResult {
                    ok: false,
                    slot: None,
                    error: Some(err.to_string()),
                }
            }
        }
    }

    async fn rtss_request_profile_update(&self) -> i64 {
        match self
            .run("[PlayOutRtss]::RequestProfileUpdate()", 3_000)
            .await
        {
            Ok(raw) => parse_flagged(&raw),
            Err(err) => {
                self.log
                    .debug(format!("RTSS profile reload could not be requested: {err}"));
                0
            }
        }
    }

    async fn hdr_state(&self, device: &str) -> Option<HdrState> {
        if !is_display_device(device) {
            return None;
        }
        match self
            .run(&format!("[PlayOutHdr]::State({})", ps_quote(device)), 3_000)
            .await
        {
            Ok(raw) => parse_hdr_state(&raw),
            Err(err) => {
                self.log
                    .debug(format!("HDR state of {device} could not be read: {err}"));
                None
            }
        }
    }

    async fn trim_working_sets(
        &self,
        pids: &[i64],
        shell: bool,
        created_before: i64,
    ) -> Result<TrimCounts> {
        if !is_trim_pid_list(pids) {
            bail!("Not a list of processes to trim");
        }
        if created_before <= 0 || created_before > MAX_SAFE_INTEGER {
            bail!("Not a time to trim before");
        }
        let list = pids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let raw = self
            .run(
                &format!(
                    "[PlayOutMemory]::Trim([int[]]@({list}), {}, [long]{created_before})",
                    ps_bool(shell)
                ),
                30_000,
            )
            .await?;
        parse_trim_result(&raw)
    }

    fn dispose(&self) {
        if let Some(worker) = self.owned.lock().take() {
            worker.dispose();
        }
    }
}
