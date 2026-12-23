//! Wake with the Xbox button (Settings > System, main/controller-wake): an Xbox controller's Xbox button wakes the PC
//! from sleep, through the Xbox Wireless Adapter or a USB cable. Ported from SoCal IT's
//! Windows11-Xbox-Controller-Wake (MIT): the Xbox devices Windows can let wake the PC are allowed to.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The administrator step: 'working' while it runs, 'declined' when its prompt was declined (asked again when the
/// setting is turned on, or off, again), 'failed' when Windows did not make every change (kept across starts).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ControllerWakeStep {
    #[default]
    #[serde(rename = "idle")]
    Idle,
    #[serde(rename = "working")]
    Working,
    #[serde(rename = "declined")]
    Declined,
    #[serde(rename = "failed")]
    Failed,
}

impl ControllerWakeStep {
    pub fn as_str(&self) -> &'static str {
        match self {
            ControllerWakeStep::Idle => "idle",
            ControllerWakeStep::Working => "working",
            ControllerWakeStep::Declined => "declined",
            ControllerWakeStep::Failed => "failed",
        }
    }
}

impl fmt::Display for ControllerWakeStep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ControllerWakeStep {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "idle" => Ok(ControllerWakeStep::Idle),
            "working" => Ok(ControllerWakeStep::Working),
            "declined" => Ok(ControllerWakeStep::Declined),
            "failed" => Ok(ControllerWakeStep::Failed),
            other => Err(anyhow::anyhow!("unknown ControllerWakeStep: {other}")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ControllerWakeStatus {
    /// The setting (settings.system.controllerWake).
    pub enabled: bool,
    /// Xbox devices Windows can let wake the PC (powercfg -devicequery wake_from_any), by their Windows names.
    pub capable: Vec<String>,
    /// Of the Xbox devices, those allowed to wake the PC now (wake_armed).
    pub armed: Vec<String>,
    /// Of the Xbox devices, those whose wake setting can be changed (wake_programmable): the ones PlayOut can allow.
    pub programmable: Vec<String>,
    /// Windows' wake lists could be read (false: the lists above are empty because they are unknown).
    pub readable: bool,
    /// An official Xbox Wireless Adapter is plugged in (USB VID 045E, PID 02FE, 0B05, 02E6, 02F9 or 091E).
    pub adapter: bool,
    /// The administrator step: 'working' while it runs, 'declined' when its prompt was declined (asked again when the
    /// setting is turned on, or off, again), 'failed' when Windows did not make every change (kept across starts).
    pub step: ControllerWakeStep,
}
