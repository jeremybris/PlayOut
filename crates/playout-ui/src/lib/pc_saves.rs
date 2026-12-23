//! PC Saves' text (the core's pc_saves): the Edit sheet's "Save folder" status line and the launch prompt's sentence.

use playout_shared::pc_saves::{PcSaveView, PcSaveViewConflict};
use playout_shared::translate_vars;

use super::format::{format_date, DateStyle};
use crate::i18n::T;

/// How the status line is drawn, beside its plain look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcSaveTone {
    Warn,
}

impl PcSaveTone {
    /// The original string ('warn').
    pub const fn as_str(&self) -> &'static str {
        match self {
            PcSaveTone::Warn => "warn",
        }
    }
}

/// The status line under a game's save folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PcSaveStatus {
    pub text: String,
    /// `Warn` for what needs the user (or went wrong).
    pub tone: Option<PcSaveTone>,
}

fn plain(text: String) -> Option<PcSaveStatus> {
    Some(PcSaveStatus { text, tone: None })
}

fn warn(text: String) -> Option<PcSaveStatus> {
    Some(PcSaveStatus {
        text,
        tone: Some(PcSaveTone::Warn),
    })
}

/// A text that is there and not empty (JavaScript's truthiness).
fn some_text(text: &Option<String>) -> Option<&str> {
    text.as_deref().filter(|s| !s.is_empty())
}

/// The status line under the game's save folder; `None` without a folder.
pub fn pc_save_status(view: &PcSaveView, t: &T, title: &str) -> Option<PcSaveStatus> {
    some_text(&view.folder)?;
    if !view.feature_on {
        return plain(t.t("pcSaves.status.featureOff"));
    }
    if let Some(confirm) = &view.confirm {
        let own_title = if confirm.title.is_empty() {
            title
        } else {
            &confirm.title
        };
        return warn(t.tv(
            "pcSaves.status.confirm",
            translate_vars! { "machine" => &confirm.machine, "title" => own_title },
        ));
    }
    if let Some(conflict) = &view.conflict {
        return warn(if conflict.gone == Some(true) {
            t.t("pcSaves.status.gone")
        } else {
            t.t("pcSaves.status.conflict")
        });
    }
    if view.running {
        return plain(t.t("pcSaves.status.running"));
    }
    if let Some(error) = some_text(&view.error) {
        return warn(t.tv("pcSaves.status.error", translate_vars! { "error" => error }));
    }
    if view.pending {
        return plain(t.t("pcSaves.status.pending"));
    }
    if let Some(synced_at) = some_text(&view.synced_at) {
        let date = format_date(Some(synced_at), Some(DateStyle::Medium), None);
        return plain(match some_text(&view.copy_machine) {
            Some(machine) => t.tv(
                "pcSaves.status.syncedAtFrom",
                translate_vars! { "date" => date, "machine" => machine },
            ),
            None => t.tv(
                "pcSaves.status.syncedAt",
                translate_vars! { "date" => date },
            ),
        });
    }
    plain(t.t("pcSaves.status.never"))
}

/// The conflict prompt's sentence (the two sides' dates when known; also "the saves are gone", conflict.gone).
pub fn pc_save_conflict_text(conflict: &PcSaveViewConflict, t: &T) -> String {
    let when = |at: &str| {
        let date = format_date(Some(at), Some(DateStyle::Medium), None);
        if date.is_empty() {
            String::new()
        } else {
            format!(" ({date})")
        }
    };
    let local_at = when(&conflict.local_at);
    let cloud_at = when(&conflict.cloud_at);
    let device = conflict.cloud_device.as_str();
    match (conflict.gone == Some(true), device.is_empty()) {
        (true, false) => t.tv(
            "pcSaves.conflict.goneTextDevice",
            translate_vars! { "cloudAt" => cloud_at, "device" => device },
        ),
        (true, true) => t.tv(
            "pcSaves.conflict.goneText",
            translate_vars! { "cloudAt" => cloud_at },
        ),
        (false, false) => t.tv(
            "pcSaves.conflict.textDevice",
            translate_vars! { "localAt" => local_at, "cloudAt" => cloud_at, "device" => device },
        ),
        (false, true) => t.tv(
            "pcSaves.conflict.text",
            translate_vars! { "localAt" => local_at, "cloudAt" => cloud_at },
        ),
    }
}
