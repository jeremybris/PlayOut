//! What the Settings > About row shows for an update of PlayOut itself: the port of lib/updates.ts.

use std::fmt;
use std::str::FromStr;

use playout_shared::translate_vars;
use playout_shared::types::{UpdateState, UpdateStatus};
use serde::{Deserialize, Serialize};

use crate::i18n::{t, tv};

/// What the row's button does. (The `null` of the TS type, no action, is `None` in [`UpdateView::action`].)
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UpdateAction {
    #[serde(rename = "check")]
    Check,
    #[serde(rename = "download")]
    Download,
    #[serde(rename = "install")]
    Install,
    #[serde(rename = "release")]
    Release,
}

impl UpdateAction {
    /// Every action, in the original's order.
    pub const ALL: &'static [UpdateAction] = &[
        UpdateAction::Check,
        UpdateAction::Download,
        UpdateAction::Install,
        UpdateAction::Release,
    ];

    /// The original string.
    pub const fn as_str(&self) -> &'static str {
        match self {
            UpdateAction::Check => "check",
            UpdateAction::Download => "download",
            UpdateAction::Install => "install",
            UpdateAction::Release => "release",
        }
    }
}

impl fmt::Display for UpdateAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for UpdateAction {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        UpdateAction::ALL
            .iter()
            .find(|action| action.as_str() == value)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("unknown UpdateAction: {value}"))
    }
}

/// The progress bar of an [`UpdateView`]: `number | 'indeterminate'` in TS.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UpdateProgress {
    /// 0-100.
    Percent(f64),
    /// The length of the step is unknown.
    Indeterminate,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpdateView {
    /// One button that follows the steps, so D-pad focus stays on it from the check to the restart.
    pub label: String,
    /// `None`: the button does nothing in this step.
    pub action: Option<UpdateAction>,
    pub text: String,
    /// `None`: no bar.
    pub progress: Option<UpdateProgress>,
}

/// JS `value.toFixed(1)`: like `{:.1}`, except that an exact tie rounds away from zero (Rust rounds it to even).
fn to_fixed1(value: f64) -> String {
    // One decimal ties exactly only on an odd number of quarters, and those are exact in binary.
    let quarters = value * 4.0;
    if quarters.fract() == 0.0 && quarters % 2.0 != 0.0 {
        return format!("{:.1}", value + value.signum() * 0.01);
    }
    format!("{value:.1}")
}

fn format_size(bytes: f64) -> String {
    let mb = bytes / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{} GB", to_fixed1(mb / 1024.0))
    } else {
        format!("{} MB", to_fixed1(mb))
    }
}

/// `Math.round`: halves go up.
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// What the Settings > About row shows for an update status.
pub fn update_view(status: &UpdateStatus) -> UpdateView {
    let check = |text: String| UpdateView {
        label: t("lib.updates.check"),
        action: Some(UpdateAction::Check),
        text,
        progress: None,
    };
    let version = status
        .version
        .clone()
        .unwrap_or_else(|| t("lib.updates.unknownVersion"));
    match status.state {
        UpdateState::Idle => check(t("lib.updates.idle")),
        UpdateState::Checking => UpdateView {
            label: t("lib.updates.checking"),
            action: None,
            text: t("lib.updates.checkingText"),
            progress: Some(UpdateProgress::Indeterminate),
        },
        UpdateState::UpToDate => check(status.message.clone().unwrap_or_else(|| {
            tv(
                "lib.updates.upToDate",
                translate_vars! { "version" => &status.current_version },
            )
        })),
        UpdateState::Available => {
            if status.manual {
                UpdateView {
                    label: t("lib.updates.openRelease"),
                    action: Some(UpdateAction::Release),
                    text: tv(
                        "lib.updates.availablePortable",
                        translate_vars! { "version" => version },
                    ),
                    progress: None,
                }
            } else {
                UpdateView {
                    label: t("lib.updates.download"),
                    action: Some(UpdateAction::Download),
                    text: tv(
                        "lib.updates.available",
                        translate_vars! { "version" => version },
                    ),
                    progress: None,
                }
            }
        }
        UpdateState::Downloading => {
            let mut parts = vec![tv(
                "lib.updates.downloadingVersion",
                translate_vars! { "version" => version },
            )];
            if let Some(total) = status.bytes_total.filter(|total| *total != 0) {
                parts.push(tv(
                    "lib.updates.bytes",
                    translate_vars! {
                        "done" => format_size(status.bytes_done.unwrap_or(0) as f64),
                        "total" => format_size(total as f64),
                    },
                ));
            }
            // 0 and NaN are falsy in JS: no speed is shown for them.
            if let Some(speed) = status
                .bytes_per_second
                .filter(|speed| *speed != 0.0 && !speed.is_nan())
            {
                parts.push(tv(
                    "lib.updates.speed",
                    translate_vars! { "size" => format_size(speed) },
                ));
            }
            let percent = status.percent.unwrap_or(0.0);
            UpdateView {
                label: tv(
                    "lib.updates.downloading",
                    translate_vars! { "percent" => js_round(percent) },
                ),
                action: None,
                text: parts.join(" · "),
                progress: Some(UpdateProgress::Percent(percent)),
            }
        }
        UpdateState::Downloaded => UpdateView {
            label: t("lib.updates.restart"),
            action: Some(UpdateAction::Install),
            text: tv(
                "lib.updates.ready",
                translate_vars! { "version" => version },
            ),
            progress: Some(UpdateProgress::Percent(100.0)),
        },
        UpdateState::Installing => UpdateView {
            label: t("lib.updates.installing"),
            action: None,
            text: tv(
                "lib.updates.installingText",
                translate_vars! { "version" => version },
            ),
            progress: Some(UpdateProgress::Indeterminate),
        },
        UpdateState::Error | UpdateState::Unsupported => check(
            status
                .message
                .clone()
                .unwrap_or_else(|| t("lib.updates.unavailable")),
        ),
    }
}
