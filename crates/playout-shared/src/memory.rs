//! "Free up memory while PlayOut is running" (Settings › System; main/performance/memory): what a cleanup pass did
//! and what the UI shows. Every technique is temporary: Windows pages the trimmed memory back in when a program needs
//! it and refills its cache by itself. Nothing is stopped, disabled or changed for good.

use serde::{Deserialize, Serialize};

use crate::types::{js_num, string_enum};

string_enum! {
    /// Why a pass ran: the button, a game starting, or available memory running low.
    MemoryPassReason {
        Manual => "manual",
        Session => "session",
        Pressure => "pressure",
    }
}

string_enum! {
    /// How far a pass reached: 'user' trims the working sets of the signed-in user's own background programs (no
    /// administrator rights); 'system' goes through the power helper and also covers other accounts' programs and
    /// Windows' memory lists.
    MemoryTier {
        User => "user",
        System => "system",
    }
}

string_enum! {
    MemoryStepState {
        Done => "done",
        Failed => "failed",
        Skipped => "skipped",
    }
}

/// One step of a pass; `detail` says why it failed or was skipped. `ms` is how long it took (whole milliseconds):
/// absent for a step that was skipped or never started, and when the time is not known.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryStep {
    pub state: MemoryStepState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ms: Option<i64>,
}

/// The steps of a pass, in the order they ran. Only `workingSets` exists in a 'user' pass.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPassSteps {
    /// Background programs' working sets trimmed (the counts are the result's trimmed / denied / skipped).
    pub working_sets: MemoryStep,
    /// Modified pages written out, so they can be reused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_list: Option<MemoryStep>,
    /// The low-priority part of Windows' standby cache dropped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low_priority_standby: Option<MemoryStep>,
    /// The whole standby cache dropped: only when little memory was free after the steps before it although the
    /// cache was large. It raises free memory, never available memory (the cache counts as available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standby: Option<MemoryStep>,
    /// Identical memory pages merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combine: Option<MemoryStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPassResult {
    /// When the pass ended (ISO 8601).
    pub at: String,
    pub reason: MemoryPassReason,
    pub tier: MemoryTier,
    #[serde(serialize_with = "js_num::serialize")]
    pub before_available_mb: f64,
    #[serde(serialize_with = "js_num::serialize")]
    pub after_available_mb: f64,
    /// afterAvailableMb - beforeAvailableMb, never negative.
    #[serde(serialize_with = "js_num::serialize")]
    pub freed_mb: f64,
    /// Programs whose working set was trimmed.
    pub trimmed: i64,
    /// Programs left alone: PlayOut, the game, the window in front, Windows, security software and the like.
    pub skipped: i64,
    /// Programs Windows did not let PlayOut trim (another account's, elevated or protected ones).
    pub denied: i64,
    pub steps: MemoryPassSteps,
    /// How long the cleanup itself took (whole milliseconds; all steps, as measured where they ran): not the wait
    /// before available memory is read again. Absent when nothing ran or the time is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    /// The pass did not finish (it timed out, or the process list could not be read).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

string_enum! {
    /// Whether the power helper can do the system-wide part: 'ready'; 'missing' / 'outdated' (install it, or the
    /// newer one, in Settings › System); 'not-answering' (installed, but it does not answer: remove it and install it
    /// again); 'unavailable' on PCs the helper is not offered on; 'unknown' until the PC has been looked at (nothing
    /// is said).
    MemorySystemTier {
        Ready => "ready",
        Missing => "missing",
        Outdated => "outdated",
        NotAnswering => "not-answering",
        Unavailable => "unavailable",
        Unknown => "unknown",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryStatus {
    /// settings.performance.memory.enabled.
    pub enabled: bool,
    /// A pass is running now.
    pub running: bool,
    pub system_wide: MemorySystemTier,
    /// The last pass of this run; null before the first.
    // Always written (`null` before the first pass), as in TS.
    #[serde(default)]
    pub last: Option<MemoryPassResult>,
}
