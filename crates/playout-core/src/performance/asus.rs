//! ASUS firmware controls through \\.\ATKACPI (the ASUS System Control Interface driver Windows installs), the way
//! G-Helper drives them: DSTS reads a device id, DEVS writes it. Opening the device needs no admin (measured on a
//! Zenbook Duo UX8407AA). Pure helpers here; the DeviceIoControl calls are in native.rs.

use std::fmt;
use std::str::FromStr;

use playout_shared::overlay::WindowsPowerMode;
use serde::{Deserialize, Serialize};

/// `ATK_DEVID`'s shape (a TS object of constants): the device ids PlayOut reads and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtkDevid {
    /// Vivobook / Zenbook thermal policy: 0 Standard, 1 Whisper, 2 Performance, 3 Full speed.
    pub vivo_mode: u32,
    /// ROG / TUF thermal policy: 0 Balanced, 1 Turbo, 2 Silent.
    pub rog_mode: u32,
    /// PL1 (Intel) / SPL (AMD), integer watts.
    pub pl1: u32,
    /// PL2 (Intel) / sPPT (AMD), integer watts.
    pub pl2: u32,
}

pub const ATK_DEVID: AtkDevid = AtkDevid {
    vivo_mode: 0x0011_0019,
    rog_mode: 0x0012_0075,
    pl1: 0x0012_00a3,
    pl2: 0x0012_00a0,
};

/// `ATK_METHOD`'s shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtkMethod {
    pub dsts: u32,
    pub devs: u32,
}

/// ACPI method tags (ASCII, little-endian).
pub const ATK_METHOD: AtkMethod = AtkMethod {
    dsts: 0x5354_5344,
    devs: 0x5356_4544,
};
pub const ATK_IOCTL: u32 = 0x0022_240c;

/// asus-wmi's DSTS presence bit.
const PRESENCE_BIT: i64 = 0x10000;

/// A raw DSTS answer: -1 when the call failed (the firmware has no such device id).
pub fn dsts_present(raw: Option<i64>) -> bool {
    matches!(raw, Some(raw) if raw >= 0 && (raw & PRESENCE_BIT) != 0)
}

/// Which thermal policy device a firmware has.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AsusModeDevice {
    #[serde(rename = "vivo")]
    Vivo,
    #[serde(rename = "rog")]
    Rog,
}

impl AsusModeDevice {
    pub fn as_str(&self) -> &'static str {
        match self {
            AsusModeDevice::Vivo => "vivo",
            AsusModeDevice::Rog => "rog",
        }
    }
}

impl fmt::Display for AsusModeDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AsusModeDevice {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "vivo" => Ok(AsusModeDevice::Vivo),
            "rog" => Ok(AsusModeDevice::Rog),
            other => Err(anyhow::anyhow!("unknown AsusModeDevice: {other}")),
        }
    }
}

pub fn asus_mode_value(device: AsusModeDevice, mode: WindowsPowerMode) -> i64 {
    match device {
        // Whisper / Standard / Performance (Full speed is left alone: it is a fan setting more than a power one).
        AsusModeDevice::Vivo => match mode {
            WindowsPowerMode::Efficiency => 1,
            WindowsPowerMode::Balanced => 0,
            WindowsPowerMode::Performance => 2,
        },
        // Silent / Balanced / Turbo.
        AsusModeDevice::Rog => match mode {
            WindowsPowerMode::Efficiency => 2,
            WindowsPowerMode::Balanced => 0,
            WindowsPowerMode::Performance => 1,
        },
    }
}

pub fn asus_mode_devid(device: AsusModeDevice) -> u32 {
    match device {
        AsusModeDevice::Vivo => ATK_DEVID.vivo_mode,
        AsusModeDevice::Rog => ATK_DEVID.rog_mode,
    }
}

/// The raw DSTS answers of the device ids PlayOut uses (-1 = not answered, null = no ATKACPI device).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AsusProbe {
    pub vivo: i64,
    pub rog: i64,
    pub pl1: i64,
    pub pl2: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AsusCaps {
    /// Which thermal policy device the firmware has (ROG first, as G-Helper picks).
    pub mode_device: Option<AsusModeDevice>,
    /// The thermal policy now, when DSTS reports it in its low 16 bits (0..3; the Zenbook answers 0x22030000 in
    /// Standard). None when it cannot be read: restoring then puts the firmware default (0) back.
    pub mode_value: Option<i64>,
    /// PL1 and PL2 both answer: watts can be set without the helper.
    pub watts: bool,
}

pub fn asus_caps(probe: Option<&AsusProbe>) -> AsusCaps {
    let Some(probe) = probe else {
        return AsusCaps {
            mode_device: None,
            mode_value: None,
            watts: false,
        };
    };
    let mode_device = if dsts_present(Some(probe.rog)) {
        Some(AsusModeDevice::Rog)
    } else if dsts_present(Some(probe.vivo)) {
        Some(AsusModeDevice::Vivo)
    } else {
        None
    };
    let raw = match mode_device {
        Some(AsusModeDevice::Rog) => probe.rog,
        Some(AsusModeDevice::Vivo) => probe.vivo,
        None => -1,
    };
    let low = raw & 0xffff;
    let max = if mode_device == Some(AsusModeDevice::Vivo) {
        3
    } else {
        2
    };
    AsusCaps {
        mode_device,
        mode_value: if mode_device.is_some() && low <= max {
            Some(low)
        } else {
            None
        },
        watts: dsts_present(Some(probe.pl1)) && dsts_present(Some(probe.pl2)),
    }
}

/// `ASUS_WATTS_RANGE`'s shape (`{ min, max }`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AsusWattsRange {
    pub min: f64,
    pub max: f64,
}

/// G-Helper's default range for the PPT device ids (no per-model data for Zenbooks).
pub const ASUS_WATTS_RANGE: AsusWattsRange = AsusWattsRange {
    min: 5.0,
    max: 150.0,
};

/// One DEVS write: the device id and the value for it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AsusWrite {
    pub devid: u32,
    pub value: i64,
}

/// The PL1 / PL2 writes for the ASUS firmware: PL1 first, then PL2. The firmware has no readback of PL2, so a
/// profile without boost watts gets PL2 = PL1 + 1 (G-Helper uses PL1; Intel wants PL2 at least 1 W above it).
pub fn asus_watts_writes(pl1: Option<i64>, pl2: Option<i64>) -> Vec<AsusWrite> {
    let mut out = Vec::new();
    if let Some(pl1) = pl1 {
        out.push(AsusWrite {
            devid: ATK_DEVID.pl1,
            value: pl1,
        });
    }
    let two = pl2.or(pl1.map(|pl1| pl1 + 1));
    if let Some(two) = two {
        out.push(AsusWrite {
            devid: ATK_DEVID.pl2,
            value: two,
        });
    }
    out
}
