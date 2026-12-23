//! Texts of Update all emulators (Settings › Emulators): the toast when a run ends, and the report lines under it.
//! Whole sentences in settingsEmulators.updateReport.*, looked up when asked so they follow the language. The port of
//! emulatorUpdateText.ts.

use playout_shared::translate_vars;
use playout_shared::types::{EmulatorUpdateItem, EmulatorUpdateItemResult, EmulatorUpdateReport};

use crate::i18n::{t, tv};
use crate::lib::format::intl::js_slice_to;
use crate::state::ui::ToastKind;

/// `UpdateReportLine.tone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateReportTone {
    Ok,
    Warn,
}

impl UpdateReportTone {
    /// The original string.
    pub const fn as_str(self) -> &'static str {
        match self {
            UpdateReportTone::Ok => "ok",
            UpdateReportTone::Warn => "warn",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReportLine {
    pub id: String,
    pub name: String,
    pub text: String,
    pub tone: UpdateReportTone,
}

/// What [`update_summary`] answers: the toast's text and kind.
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateSummary {
    pub text: String,
    pub tone: ToastKind,
}

/// A version as shown: long ones (a commit hash) cut to 24 characters.
fn shown(version: Option<&str>) -> String {
    let Some(version) = version.filter(|version| !version.is_empty()) else {
        return t("settingsEmulators.updateReport.unknownVersion");
    };
    if version.encode_utf16().count() > 24 {
        format!("{}…", js_slice_to(version, 23))
    } else {
        version.to_string()
    }
}

/// One emulator's line: a whole sentence per outcome, the channel (an id such as "dev") as a variable.
pub fn update_line(item: &EmulatorUpdateItem) -> UpdateReportLine {
    let channel = item
        .channel
        .as_deref()
        .filter(|channel| !channel.is_empty() && *channel != "stable");
    let (text, tone) = match item.result {
        EmulatorUpdateItemResult::Updated => {
            let (from, to) = (shown(item.from.as_deref()), shown(item.to.as_deref()));
            let text = match channel {
                Some(channel) => tv(
                    "settingsEmulators.updateReport.updatedChannel",
                    translate_vars! { "from" => from, "to" => to, "channel" => channel },
                ),
                None => tv(
                    "settingsEmulators.updateReport.updated",
                    translate_vars! { "from" => from, "to" => to },
                ),
            };
            (text, UpdateReportTone::Ok)
        }
        EmulatorUpdateItemResult::Current => {
            let version = shown(item.to.as_deref().or(item.from.as_deref()));
            let text = match channel {
                Some(channel) => tv(
                    "settingsEmulators.updateReport.currentChannel",
                    translate_vars! { "version" => version, "channel" => channel },
                ),
                None => tv(
                    "settingsEmulators.updateReport.current",
                    translate_vars! { "version" => version },
                ),
            };
            (text, UpdateReportTone::Ok)
        }
        EmulatorUpdateItemResult::Running => (
            t("settingsEmulators.updateReport.running"),
            UpdateReportTone::Warn,
        ),
        EmulatorUpdateItemResult::Unavailable => (
            t("settingsEmulators.updateReport.unavailable"),
            UpdateReportTone::Ok,
        ),
        EmulatorUpdateItemResult::Failed => {
            let text = match item.error.as_deref().filter(|error| !error.is_empty()) {
                Some(error) => tv(
                    "settingsEmulators.updateReport.failedWhy",
                    translate_vars! { "error" => error },
                ),
                None => t("settingsEmulators.updateReport.failed"),
            };
            (text, UpdateReportTone::Warn)
        }
    };
    UpdateReportLine {
        id: item.id.clone(),
        name: item.name.clone(),
        text,
        tone,
    }
}

pub fn update_report_lines(report: &EmulatorUpdateReport) -> Vec<UpdateReportLine> {
    report.items.iter().map(update_line).collect()
}

/// The toast when a run ends: what changed, and what needs the user.
pub fn update_summary(report: &EmulatorUpdateReport) -> UpdateSummary {
    let by = |result: EmulatorUpdateItemResult| {
        report
            .items
            .iter()
            .filter(|item| item.result == result)
            .count()
    };
    let updated = by(EmulatorUpdateItemResult::Updated);
    let current = by(EmulatorUpdateItemResult::Current);
    let running = by(EmulatorUpdateItemResult::Running);
    let failed = by(EmulatorUpdateItemResult::Failed);
    if report.items.is_empty() {
        return UpdateSummary {
            text: t("settingsEmulators.updateReport.summary.none"),
            tone: ToastKind::Info,
        };
    }
    // Each count is a phrase of its own with its own plural; ' · ' joins them.
    let parts: Vec<String> = [
        ("settingsEmulators.updateReport.summary.updated", updated),
        ("settingsEmulators.updateReport.summary.current", current),
        ("settingsEmulators.updateReport.summary.running", running),
        ("settingsEmulators.updateReport.summary.failed", failed),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .map(|(key, count)| tv(key, translate_vars! { "count" => count }))
    .collect();
    if parts.is_empty() {
        return UpdateSummary {
            text: t("settingsEmulators.updateReport.summary.noneNewer"),
            tone: ToastKind::Info,
        };
    }
    UpdateSummary {
        text: parts.join(" · "),
        tone: if failed > 0 {
            ToastKind::Warning
        } else if updated > 0 {
            ToastKind::Success
        } else if running > 0 {
            ToastKind::Warning
        } else {
            ToastKind::Info
        },
    }
}
