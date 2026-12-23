//! Intel RAPL package power limit (MSR_PKG_POWER_LIMIT 0x610), as the power helper reads and writes it through
//! PawnIO's IntelMSR module. The helper's C# does the same arithmetic (helper/csharp.rs); this copy is the reference
//! its tests compare against, and lets the main process show what a raw value means.
//!
//! Layout (Intel SDM vol. 4, MSR_PKG_POWER_LIMIT): PL1 bits 14:0, enable 15, clamp 16, time window 23:17; PL2 bits
//! 46:32, enable 47, clamp 48, time window 55:49; lock 63. Values are in the power unit of MSR_RAPL_POWER_UNIT (0x606)
//! bits 3:0: 1 / 2^n watts (n = 3 on most parts: 1/8 W).
//!
//! PORT-NOTE: the TypeScript used `bigint` for the 64-bit register values; here they are `u64`.

use serde::{Deserialize, Serialize};

pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;
pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;
pub const MSR_PKG_ENERGY_STATUS: u32 = 0x611;
pub const MSR_PKG_POWER_INFO: u32 = 0x614;

const FIELD: u64 = 0x7fff;
const PL1_ENABLE: u64 = 1 << 15;
const PL2_ENABLE: u64 = 1 << 47;
const LOCK: u64 = 1 << 63;

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// Watts per power unit, from MSR 0x606.
pub fn power_unit_watts(units: u64) -> f64 {
    1.0 / 2f64.powi((units & 0xf) as i32)
}

/// Joules per energy-status count, from MSR 0x606 bits 12:8.
pub fn energy_unit_joules(units: u64) -> f64 {
    1.0 / 2f64.powi(((units >> 8) & 0x1f) as i32)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PkgPowerLimit {
    pub pl1: f64,
    pub pl1_enabled: bool,
    pub pl2: f64,
    pub pl2_enabled: bool,
    /// Bit 63: the firmware locked the register until reset; writes are ignored.
    pub locked: bool,
}

pub fn decode_power_limit(value: u64, unit_watts: f64) -> PkgPowerLimit {
    PkgPowerLimit {
        pl1: (value & FIELD) as f64 * unit_watts,
        pl1_enabled: (value & PL1_ENABLE) != 0,
        pl2: ((value >> 32) & FIELD) as f64 * unit_watts,
        pl2_enabled: (value & PL2_ENABLE) != 0,
        locked: (value & LOCK) != 0,
    }
}

fn to_units(watts: f64, unit_watts: f64) -> u64 {
    let n = js_round(watts / unit_watts);
    // PORT-NOTE: a NaN (0 / 0, or a NaN limit) made `BigInt(NaN)` throw in TypeScript; here it is the smallest
    // limit (1 unit), the careful side of the field. No caller passes one: the limits are validated watts.
    if n.is_nan() {
        return 1;
    }
    n.max(1.0).min(FIELD as f64) as u64
}

/// The new MSR 0x610 value: PL1 and/or PL2 replaced (None keeps that half untouched) and its enable bit set; the
/// clamp bits, time windows and every other bit are kept as the firmware set them.
pub fn encode_power_limit(
    current: u64,
    unit_watts: f64,
    pl1: Option<f64>,
    pl2: Option<f64>,
) -> u64 {
    let mut v = current;
    if let Some(pl1) = pl1 {
        v = (v & !FIELD) | to_units(pl1, unit_watts) | PL1_ENABLE;
    }
    if let Some(pl2) = pl2 {
        v = (v & !(FIELD << 32)) | (to_units(pl2, unit_watts) << 32) | PL2_ENABLE;
    }
    v
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PkgPowerInfo {
    /// Thermal spec power (the TDP), watts; 0 when the CPU does not report it.
    pub tdp: f64,
    pub min: f64,
    pub max: f64,
}

/// MSR_PKG_POWER_INFO (0x614): TDP bits 14:0, minimum 30:16, maximum 46:32.
pub fn decode_power_info(value: u64, unit_watts: f64) -> PkgPowerInfo {
    PkgPowerInfo {
        tdp: (value & FIELD) as f64 * unit_watts,
        min: ((value >> 16) & FIELD) as f64 * unit_watts,
        max: ((value >> 32) & FIELD) as f64 * unit_watts,
    }
}

/// What [`intel_watts_range`] gives (TS `{ min, max }`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntelWattsRange {
    pub min: f64,
    pub max: f64,
}

/// The watts range offered for an Intel CPU: at least 5 W (or its reported minimum), at most its reported maximum,
/// else 2.5 x TDP, else 115 W (Intel's mobile parts report 0 in some fields).
pub fn intel_watts_range(info: &PkgPowerInfo) -> IntelWattsRange {
    let min = info.min.ceil().max(5.0);
    let max = if info.max >= min + 1.0 {
        info.max.floor()
    } else if info.tdp > 0.0 {
        (info.tdp * 2.5).floor().max(min + 1.0)
    } else {
        115.0
    };
    IntelWattsRange { min, max }
}
