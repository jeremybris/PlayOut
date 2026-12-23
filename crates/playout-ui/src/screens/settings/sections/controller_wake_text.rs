//! The line under Settings › System › Wake with the Xbox button: the port of controllerWakeText.ts.

use playout_shared::controller_wake::{ControllerWakeStatus, ControllerWakeStep};
use playout_shared::translate_vars;

use crate::i18n::{t, tv};

/// Whether the line under the switch shows: always while it is on; while it is off, only for a step to report.
pub fn show_controller_wake_text(s: &ControllerWakeStatus) -> bool {
    s.enabled || s.step != ControllerWakeStep::Idle
}

/// Settings › System › Wake with the Xbox button: the line under the switch. Each case is one whole sentence in the
/// language files (settingsSystem.controllerWake.*), with the device names as variables.
pub fn controller_wake_text(s: &ControllerWakeStatus) -> String {
    if s.step == ControllerWakeStep::Working {
        return t("settingsSystem.controllerWake.working");
    }
    if !s.enabled {
        return match s.step {
            ControllerWakeStep::Declined => t("settingsSystem.controllerWake.offDeclined"),
            ControllerWakeStep::Failed if !s.armed.is_empty() => tv(
                "settingsSystem.controllerWake.offFailedFor",
                translate_vars! { "devices" => s.armed.join(", ") },
            ),
            ControllerWakeStep::Failed => t("settingsSystem.controllerWake.offFailed"),
            ControllerWakeStep::Idle | ControllerWakeStep::Working => String::new(),
        };
    }
    if !s.readable {
        return t("settingsSystem.controllerWake.unreadable");
    }
    if s.step == ControllerWakeStep::Declined {
        return t("settingsSystem.controllerWake.declined");
    }
    let refused: Vec<&str> = s
        .programmable
        .iter()
        .filter(|name| !s.armed.contains(name))
        .map(String::as_str)
        .collect();
    let wakes = s.armed.join(", ");
    if s.step == ControllerWakeStep::Failed && !refused.is_empty() {
        let refused = refused.join(", ");
        return if wakes.is_empty() {
            tv(
                "settingsSystem.controllerWake.refused",
                translate_vars! { "refused" => refused },
            )
        } else {
            tv(
                "settingsSystem.controllerWake.refusedBeside",
                translate_vars! { "wakes" => wakes, "refused" => refused },
            )
        };
    }
    if !wakes.is_empty() {
        return tv(
            "settingsSystem.controllerWake.wakes",
            translate_vars! { "devices" => wakes },
        );
    }
    if !refused.is_empty() {
        return tv(
            "settingsSystem.controllerWake.waiting",
            translate_vars! { "devices" => refused.join(", ") },
        );
    }
    if !s.capable.is_empty() {
        return tv(
            "settingsSystem.controllerWake.locked",
            translate_vars! { "devices" => s.capable.join(", ") },
        );
    }
    if s.adapter {
        t("settingsSystem.controllerWake.adapterCannotWake")
    } else {
        t("settingsSystem.controllerWake.noDevice")
    }
}
