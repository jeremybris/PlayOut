//! The home button, the in-game overlay and what it controls (docs/home-overlay.md): shared between the main process,
//! the main window and the overlay window.

use std::sync::LazyLock;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::types::string_enum;

string_enum! {
    /// A controller button (see `PAD_BUTTONS` for the bit order).
    PadButton {
        A => "a",
        B => "b",
        X => "x",
        Y => "y",
        Lb => "lb",
        Rb => "rb",
        Lt => "lt",
        Rt => "rt",
        View => "view",
        Menu => "menu",
        Ls => "ls",
        Rs => "rs",
        Up => "up",
        Down => "down",
        Left => "left",
        Right => "right",
        Guide => "guide",
    }
}

/// Controller buttons, in the bit order the native host reports them (a = bit 0 … guide = bit 16).
pub const PAD_BUTTONS: [PadButton; 17] = [
    PadButton::A,
    PadButton::B,
    PadButton::X,
    PadButton::Y,
    PadButton::Lb,
    PadButton::Rb,
    PadButton::Lt,
    PadButton::Rt,
    PadButton::View,
    PadButton::Menu,
    PadButton::Ls,
    PadButton::Rs,
    PadButton::Up,
    PadButton::Down,
    PadButton::Left,
    PadButton::Right,
    PadButton::Guide,
];

impl PadButton {
    /// The button's bit in a pad's `buttons` mask (its place in `PAD_BUTTONS`).
    pub fn bit(&self) -> u32 {
        PAD_BUTTONS.iter().position(|b| b == self).unwrap_or(0) as u32
    }

    /// How the button is shown (`PAD_BUTTON_LABELS`).
    pub fn label(&self) -> &'static str {
        match self {
            PadButton::A => "A",
            PadButton::B => "B",
            PadButton::X => "X",
            PadButton::Y => "Y",
            PadButton::Lb => "LB",
            PadButton::Rb => "RB",
            PadButton::Lt => "LT",
            PadButton::Rt => "RT",
            PadButton::View => "View",
            PadButton::Menu => "Menu",
            PadButton::Ls => "Left stick",
            PadButton::Rs => "Right stick",
            PadButton::Up => "D-pad up",
            PadButton::Down => "D-pad down",
            PadButton::Left => "D-pad left",
            PadButton::Right => "D-pad right",
            PadButton::Guide => "Home (Guide / PS)",
        }
    }
}

/// How each button is shown (Xbox names; the PS names follow in parentheses where they differ).
pub static PAD_BUTTON_LABELS: LazyLock<IndexMap<PadButton, &'static str>> =
    LazyLock::new(|| PAD_BUTTONS.iter().map(|b| (*b, b.label())).collect());

pub fn buttons_of(mask: u32) -> Vec<PadButton> {
    PAD_BUTTONS
        .iter()
        .enumerate()
        .filter(|(i, _)| (mask & (1 << i)) != 0)
        .map(|(_, b)| *b)
        .collect()
}

pub fn mask_of(buttons: &[PadButton]) -> u32 {
    buttons.iter().fold(0, |m, b| m | (1 << b.bit()))
}

/// A connected controller as the native host sees it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PadInfo {
    /// 'xinput:0'…'xinput:3', or 'sdl:<instance id>'.
    pub id: String,
    pub name: String,
    /// Buttons held right now (PadButton bits).
    pub buttons: u32,
    /// Sticks and triggers, for the in-game overlay's navigation (it gets no focus, so it cannot read the pads itself):
    /// [leftX, leftY, rightX, rightY] in -1..1 (up is negative, as the browser Gamepad API), and [leftTrigger,
    /// rightTrigger] in 0..1. Absent from a reader that does not send them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axes: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub triggers: Option<[f64; 2]>,
}

/// The pads as the in-game overlay sees them ('overlay:pad', sent only while it is open).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OverlayPadState {
    pub pads: Vec<PadInfo>,
}

string_enum! {
    /// The controller reader's state (`HomeButtonStatus.reader.state`).
    HomeButtonStatusReaderState {
        Starting => "starting",
        Running => "running",
        Unavailable => "unavailable",
    }
}

/// The controller reader: 'starting', 'running', or 'unavailable' (with why).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HomeButtonStatusReader {
    pub state: HomeButtonStatusReaderState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// The home button's state (Settings › Controls).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HomeButtonStatus {
    pub enabled: bool,
    /// The controller reader: 'starting', 'running', or 'unavailable' (with why).
    pub reader: HomeButtonStatusReader,
    pub pads: Vec<PadInfo>,
    /// Steam's "Guide button focuses Steam" and in-game overlay settings: what PlayOut did about them.
    pub steam: OverrideStatus,
    /// Xbox Game Bar's controller button.
    pub game_bar: OverrideStatus,
    /// Another program using the same buttons (Winhanced's View + Menu), in one sentence; absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash: Option<String>,
}

string_enum! {
    /// 'off': the override is not wanted (setting off, or the combo has no Guide); 'applied': PlayOut changed it and
    /// will put it back; 'already': it was already off; 'missing': the program is not installed; 'pending': waiting
    /// (Steam closing); 'error': it could not be changed (see message).
    OverrideStatusState {
        Off => "off",
        Applied => "applied",
        Already => "already",
        Missing => "missing",
        Pending => "pending",
        Error => "error",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OverrideStatus {
    /// See `OverrideStatusState`.
    pub state: OverrideStatusState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// While Settings records a new combo: the buttons held so far and whether the capture finished.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ComboCaptureEvent {
    pub held: Vec<PadButton>,
    /// The combo recorded (every button released after holding these), or absent while still recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<Vec<PadButton>>,
}

string_enum! {
    PowerProfileId {
        Silent => "silent",
        Balanced => "balanced",
        Performance => "performance",
        Custom => "custom",
    }
}

pub const POWER_PROFILE_IDS: [PowerProfileId; 4] = [
    PowerProfileId::Silent,
    PowerProfileId::Balanced,
    PowerProfileId::Performance,
    PowerProfileId::Custom,
];

string_enum! {
    /// What the overlay's Power section can put in effect: a profile, or Dynamic TDP (the power helper changes the
    /// watts to hold a frame rate; docs/home-overlay.md, Dynamic TDP). Dynamic needs the helper
    /// (PerformanceStatus.helper).
    PowerChoice {
        Silent => "silent",
        Balanced => "balanced",
        Performance => "performance",
        Custom => "custom",
        Dynamic => "dynamic",
    }
}

pub const POWER_CHOICES: [PowerChoice; 5] = [
    PowerChoice::Silent,
    PowerChoice::Balanced,
    PowerChoice::Performance,
    PowerChoice::Custom,
    PowerChoice::Dynamic,
];

impl From<PowerProfileId> for PowerChoice {
    fn from(id: PowerProfileId) -> Self {
        match id {
            PowerProfileId::Silent => PowerChoice::Silent,
            PowerProfileId::Balanced => PowerChoice::Balanced,
            PowerProfileId::Performance => PowerChoice::Performance,
            PowerProfileId::Custom => PowerChoice::Custom,
        }
    }
}

impl PowerChoice {
    /// The profile this choice is; None for Dynamic TDP.
    pub fn profile_id(&self) -> Option<PowerProfileId> {
        match self {
            PowerChoice::Silent => Some(PowerProfileId::Silent),
            PowerChoice::Balanced => Some(PowerProfileId::Balanced),
            PowerChoice::Performance => Some(PowerProfileId::Performance),
            PowerChoice::Custom => Some(PowerProfileId::Custom),
            PowerChoice::Dynamic => None,
        }
    }
}

/// Dynamic TDP's target frame rate range and default (`DYNAMIC_FPS`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DynamicFpsRange {
    pub min: i64,
    pub max: i64,
    pub default: i64,
}

/// Dynamic TDP's target frame rate: range, default and the overlay's presets.
pub const DYNAMIC_FPS: DynamicFpsRange = DynamicFpsRange {
    min: 20,
    max: 240,
    default: 60,
};
pub const DYNAMIC_FPS_PRESETS: &[i64] = &[30, 40, 45, 60, 90, 120];

string_enum! {
    WindowsPowerMode {
        Efficiency => "efficiency",
        Balanced => "balanced",
        Performance => "performance",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PowerProfileConfig {
    /// Windows power mode while the profile is on.
    pub power_mode: WindowsPowerMode,
    /// CPU maximum state, 5-100 %.
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub cpu_max_percent: f64,
    pub cpu_boost: bool,
    /// Sustained power limit in watts (PL1 / STAPM), with the power helper; null leaves it.
    #[serde(default)]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub watts: Option<f64>,
    /// Short boost limit in watts (PL2 / fast), with the power helper; null leaves it.
    #[serde(default)]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub boost_watts: Option<f64>,
}

string_enum! {
    /// 'unsupported': this CPU or PC has no supported method; 'not-installed': the helper can be installed (one admin
    /// prompt); 'ready': installed and answering; 'error': installed but failing (see message).
    WattsBackendStatusState {
        Unsupported => "unsupported",
        NotInstalled => "not-installed",
        Ready => "ready",
        Error => "error",
    }
}

/// The watts backend (the elevated power helper).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WattsBackendStatus {
    /// See `WattsBackendStatusState`.
    pub state: WattsBackendStatusState,
    /// The method: 'ryzenadj' (AMD), 'intel-msr' (Intel through PawnIO), 'asus-wmi' (ASUS laptops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<String>,
    /// Allowed range for this PC, watts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub min_watts: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub max_watts: Option<f64>,
    /// What the CPU runs at now, when the backend can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub current_watts: Option<f64>,
    /// The power helper's protocol version (helper methods, when it answered).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

string_enum! {
    /// The power helper for Dynamic TDP: 'ready' = installed, answering with a watts method (Intel MSR or Ryzen SMU)
    /// and new enough to measure frame rates; 'outdated' = installed but needs an update (one administrator prompt);
    /// 'missing' = can be installed; 'none' = not on this PC (no helper method, ASUS firmware watts, watts turned off,
    /// or not answering).
    PowerHelperState {
        Ready => "ready",
        Outdated => "outdated",
        Missing => "missing",
        None => "none",
    }
}

string_enum! {
    /// 'idle': no game runs (Windows keeps its own watts); 'measuring': waiting for frames; 'holding': on target;
    /// 'raising' / 'lowering': just changed the watts; 'settling': waiting for a change to show; 'plateau': more watts
    /// gave no more frames, so it stopped climbing; 'max' / 'min': at the end of the range; 'no-fps': no frames
    /// measured (a safe middle value is used).
    DynamicTdpStatusState {
        Idle => "idle",
        Measuring => "measuring",
        Holding => "holding",
        Raising => "raising",
        Lowering => "lowering",
        Settling => "settling",
        Plateau => "plateau",
        Max => "max",
        Min => "min",
        NoFps => "no-fps",
    }
}

/// What Dynamic TDP is doing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DynamicTdpStatus {
    pub target_fps: i64,
    /// See `DynamicTdpStatusState`.
    pub state: DynamicTdpStatusState,
    /// The measured frame rate (smoothed), when frames are coming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub frame_time_ms: Option<f64>,
    /// The sustained limit Dynamic TDP set, watts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub watts: Option<f64>,
}

string_enum! {
    /// Why a profile is in effect: the running game's profile, the default, or chosen in the overlay.
    PerformanceStatusSource {
        Game => "game",
        Default => "default",
        Manual => "manual",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceStatus {
    /// The profile (or Dynamic TDP) in effect, or null when PlayOut left Windows as it is.
    #[serde(default)]
    pub active: Option<PowerChoice>,
    /// Why it is in effect: the running game's profile, the default, or chosen in the overlay.
    #[serde(default)]
    pub source: Option<PerformanceStatusSource>,
    /// The running game, when one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    /// The running game's own profile, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_profile: Option<PowerChoice>,
    /// The running game's own Dynamic TDP target, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_target_fps: Option<i64>,
    pub watts: WattsBackendStatus,
    /// Whether Dynamic TDP is available (absent: not known yet, treated as 'none').
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<PowerHelperState>,
    /// Dynamic TDP's readout while it is the choice in effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<DynamicTdpStatus>,
    /// The last apply's problem, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DisplayMode {
    pub width: i64,
    pub height: i64,
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub hz: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DisplayStatus {
    /// The monitor the overlay is on (the game's).
    pub name: String,
    pub current: DisplayMode,
    pub modes: Vec<DisplayMode>,
}

string_enum! {
    MediaAction {
        Play => "play",
        Pause => "pause",
        Toggle => "toggle",
        Next => "next",
        Previous => "previous",
    }
}

string_enum! {
    /// A media session's playback state (`MediaSession.status`).
    MediaSessionStatus {
        Playing => "playing",
        Paused => "paused",
        Stopped => "stopped",
        Other => "other",
    }
}

/// What Windows is playing (the current media session), or null for nothing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MediaSession {
    /// The app (its AppUserModelId: 'Spotify.exe', a browser…).
    pub app: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub status: MediaSessionStatus,
    /// Album art as a data: URL, when the app shares it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art: Option<String>,
    pub can_next: bool,
    pub can_previous: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MusicTrack {
    /// Path relative to the music folder, forward slashes.
    pub path: String,
    pub title: String,
    /// The folder it is in (often the artist or album).
    pub folder: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct MusicLibrary {
    #[serde(default)]
    pub folder: Option<String>,
    pub tracks: Vec<MusicTrack>,
}

/// The overlay window's state, for both windows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct OverlayState {
    pub open: bool,
    /// The game the overlay opened over (PlayOut's game, when it is one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
    /// The foreground program it opened over (its exe name), when not a PlayOut game.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    /// That program is paused while the overlay is open (Settings › Controls › Pause the game).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// The overlay is drawn inside the game (the in-game overlay), not as PlayOut's overlay window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingame: Option<bool>,
}
