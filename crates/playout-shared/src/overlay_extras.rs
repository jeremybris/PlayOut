//! The overlay's extra quick settings (docs/home-overlay.md): the live FPS and watts header chips, the frame rate
//! limit (RivaTuner Statistics Server, per game), "Sync FPS + refresh", the performance overlay drawn by RTSS, Auto HDR
//! and the CPU boost tile. Shared between the main process (main/overlay/extras.ts, main/rtss) and the overlay.

use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};

use crate::overlay::{PowerChoice, PowerProfileId};

use crate::types::string_enum;

/// The frame rate limits the drawer offers (0 = unlimited, shown as ∞); the display's current rate is added.
pub const FRAME_LIMIT_PRESETS: &[i64] = &[30, 40, 45, 60, 72, 90, 120];
/// Highest limit accepted (RTSS allows more, but nothing above a 1000 Hz display makes sense).
pub const FRAME_LIMIT_MAX: i64 = 1000;

/// The drawer's choices: 0 (∞), the presets and the display's rate (rounded) when not one of them, ascending.
pub fn frame_limit_options(hz: Option<f64>) -> Vec<i64> {
    let mut out: Vec<i64> = FRAME_LIMIT_PRESETS.to_vec();
    // Math.round: halves go up.
    let rate = match hz {
        Some(hz) if hz.is_finite() => (hz + 0.5).floor(),
        _ => 0.0,
    };
    if rate > 1.0 && rate <= FRAME_LIMIT_MAX as f64 {
        let rate = rate as i64;
        if !out.contains(&rate) {
            out.push(rate);
        }
    }
    out.sort_unstable();
    let mut all = Vec::with_capacity(out.len() + 1);
    all.push(0);
    all.extend(out);
    all
}

/// The frame limit and Sync FPS + refresh tiles passed the in-game check (2026-11-15, TowerFall Ascension, RTSS 7.3.7:
/// ~138 FPS uncapped, 30 with Limit=30, 43-45 with 45, ~135 again after ∞ removed the profile PlayOut had created; each
/// change took effect within about 2 s of PlayOut's profile reload). Set false to hide them again
/// (PLAYOUT_RTSS_TILES=1 still turns them on for a check).
pub const RTSS_TILES_VERIFIED: bool = true;

/// The performance overlay tile passed the in-game check (2026-11-14, Spelunky 2: PlayOut's text drawn by RivaTuner in
/// the game's corner, updated each second, and the slot released afterwards).
pub const RTSS_OSD_VERIFIED: bool = true;

/// The performance overlay: 0 off, 1 FPS, 2 FPS + frame time + CPU % + GPU % + watts, 3 adds RAM, battery and time.
#[derive(
    Serialize_repr,
    Deserialize_repr,
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
)]
#[repr(u8)]
pub enum PerfOverlayLevel {
    /// 0: off.
    #[default]
    Off = 0,
    /// 1: FPS.
    Fps = 1,
    /// 2: FPS + frame time + CPU % + GPU % + watts.
    Detailed = 2,
    /// 3: adds RAM, battery and time.
    Full = 3,
}

impl PerfOverlayLevel {
    /// The level's number (0-3).
    pub fn as_u8(&self) -> u8 {
        *self as u8
    }

    /// The level of a number; None when it is not 0-3.
    pub fn from_u8(level: u8) -> Option<Self> {
        PERF_OVERLAY_LEVELS
            .iter()
            .copied()
            .find(|l| l.as_u8() == level)
    }
}

pub const PERF_OVERLAY_LEVELS: &[PerfOverlayLevel] = &[
    PerfOverlayLevel::Off,
    PerfOverlayLevel::Fps,
    PerfOverlayLevel::Detailed,
    PerfOverlayLevel::Full,
];

string_enum! {
    /// The presets whose CPU boost the tile overrides (Custom's own cpuBoost is edited directly).
    BoostPresetId {
        Silent => "silent",
        Balanced => "balanced",
        Performance => "performance",
    }
}

impl From<BoostPresetId> for PowerProfileId {
    fn from(id: BoostPresetId) -> Self {
        match id {
            BoostPresetId::Silent => PowerProfileId::Silent,
            BoostPresetId::Balanced => PowerProfileId::Balanced,
            BoostPresetId::Performance => PowerProfileId::Performance,
        }
    }
}

impl BoostPresetId {
    /// The preset a profile is; None for Custom.
    pub fn from_profile(id: PowerProfileId) -> Option<Self> {
        match id {
            PowerProfileId::Silent => Some(BoostPresetId::Silent),
            PowerProfileId::Balanced => Some(BoostPresetId::Balanced),
            PowerProfileId::Performance => Some(BoostPresetId::Performance),
            PowerProfileId::Custom => None,
        }
    }
}

string_enum! {
    /// 'missing' = not installed; 'stopped' = installed, not running (its shared memory is absent); 'running' = its
    /// shared memory answers (signature 'RTSS', v2.x).
    RtssStatusState {
        Missing => "missing",
        Stopped => "stopped",
        Running => "running",
    }
}

/// RivaTuner Statistics Server on this PC: 'missing' = not installed; 'stopped' = installed, not running (its shared
/// memory is absent); 'running' = its shared memory answers (signature 'RTSS', v2.x).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RtssStatus {
    pub state: RtssStatusState,
    /// Its version from the registry (ProductVersion), e.g. '7.3.7'.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Why a tile cannot act, in one sentence for the tile's detail line; absent when it can. Used by every tile below.
pub type TileReason = String;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FrameLimitStatus {
    /// The tile can change the limit now (RTSS running, power helper ready at protocol >= 3, a game to apply it to).
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TileReason>,
    /// The limit in effect for the target: 0 = unlimited. With sync on, the display's rate.
    pub fps: i64,
    /// The game's own remembered choice (0 = unlimited), regardless of sync.
    pub chosen: i64,
    /// What the drawer lists: 0 first, then FRAME_LIMIT_PRESETS and the display's current rate, ascending.
    pub options: Vec<i64>,
    /// The program the limit applies to (RTSS's per-exe profile), e.g. 'JWE3.exe'; absent without a target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// The PlayOut game it is remembered for; absent when the target is a program PlayOut did not start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SyncRefreshStatus {
    /// settings.performance.syncFpsToRefresh.
    pub enabled: bool,
    /// Same availability as the frame limit (sync drives it).
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TileReason>,
    /// The display's current rate, rounded (what the limit follows while on); absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hz: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PerfOverlayStatus {
    /// settings.performance.perfOverlay.
    pub level: PerfOverlayLevel,
    /// RTSS is running (the overlay is drawn by it).
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TileReason>,
    /// The overlay is being drawn now (a game runs and the level is not 0).
    pub drawing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AutoHdrStatus {
    /// The global AutoHDREnable token: true = 1, false = 0, null = not set / unreadable.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Windows HDR is on for the overlay's display: null when it could not be read.
    #[serde(default)]
    pub hdr_on: Option<bool>,
    /// False while Windows HDR is off for the display (reason says so) or the value cannot be written.
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TileReason>,
    /// Always 'Applies to PlayOut games started next, only while they run' (the tile's detail line).
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CpuBoostStatus {
    /// Boost in the config in effect (the active profile's, with its override).
    pub enabled: bool,
    /// False while Dynamic TDP is in effect ('Managed by Dynamic TDP') or no profile is ('Windows controls it').
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<TileReason>,
    /// The profile the tile changes (custom: its own cpuBoost; a preset: settings.performance.boostOverrides).
    #[serde(default)]
    pub profile: Option<PowerChoice>,
    /// A preset's override is in force (its built-in value is the other one).
    pub overridden: bool,
}

/// Everything the extra tiles show; emitted on 'overlay:extras' whenever any part changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct OverlayExtrasStatus {
    pub rtss: RtssStatus,
    /// The frame limit and sync tiles are offered (RTSS_TILES_VERIFIED); hidden when false.
    pub rtss_tiles: bool,
    /// The performance overlay tile is offered (RTSS_OSD_VERIFIED); hidden when false.
    pub osd_tile: bool,
    pub frame_limit: FrameLimitStatus,
    pub sync: SyncRefreshStatus,
    pub perf_overlay: PerfOverlayStatus,
    pub auto_hdr: AutoHdrStatus,
    pub cpu_boost: CpuBoostStatus,
    /// Another program also driving RTSS (Winhanced), in one sentence; absent when none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash: Option<String>,
}

string_enum! {
    /// Where a live frame rate came from: RTSS's shared memory, or the power helper's PresentMon (Dynamic TDP).
    LiveStatsFpsSource {
        Rtss => "rtss",
        Presentmon => "presentmon",
    }
}

/// The header chips' live readings, polled about once a second while the overlay is open.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LiveStats {
    /// The game's frame rate (whole frames), or null when none is measured.
    #[serde(default)]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub fps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub frame_time_ms: Option<f64>,
    /// Where fps came from: RTSS's shared memory, or the power helper's PresentMon (Dynamic TDP).
    #[serde(default)]
    pub fps_source: Option<LiveStatsFpsSource>,
    /// The CPU's power now, or Dynamic TDP's set watts, rounded; null when unknown (the chip hides).
    #[serde(default)]
    #[serde(serialize_with = "crate::types::js_num::serialize")]
    pub watts: Option<f64>,
}

/// One value of an Intel graphics driver setting (`IntelFeatureStatus.options`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntelFeatureStatusOption {
    pub key: String,
    pub label: String,
}

/// One Intel graphics driver setting (main/intel/intel-graphics.ts, through the Intel Graphics Control Library).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntelFeatureStatus {
    pub supported: bool,
    /// The current value as one of `options[].key`; null when unknown.
    #[serde(default)]
    pub value: Option<String>,
    /// The values the driver lists, in its order ('off', 'auto:balanced', ...).
    pub options: Vec<IntelFeatureStatusOption>,
    /// Why the feature is unavailable (supported false) or the last error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// This PC has no Intel graphics driver or adapter for it (64-bit included): the tile is not shown at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent: Option<bool>,
}

/// The Intel driver settings the overlay offers; a feature is absent when this PC has no Intel driver for it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct IntelGraphicsStatus {
    /// Endurance Gaming: the driver's battery saver for games (global, every game).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endurance_gaming: Option<IntelFeatureStatus>,
    /// Never set: the frame generation override is not offered (the probed driver lists no values for it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_gen_override: Option<IntelFeatureStatus>,
}
