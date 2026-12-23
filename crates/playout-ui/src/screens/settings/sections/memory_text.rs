//! Settings › System › Memory: the lines under "Free up memory while PlayOut is running". They call `t()` when asked,
//! so they follow the language picked in Settings › System › Language (never kept in a constant). The port of
//! sections/memoryText.ts.

use playout_shared::memory::{MemoryPassResult, MemoryStatus, MemorySystemTier};
use playout_shared::translate_vars;

use crate::i18n::{t, tv};
use crate::lib::format::format_megabytes;
use crate::lib::format::intl::{date_parse, js_round};

pub fn memory_description() -> String {
    t("settingsSystem.memory.description")
}

/// 'just now', '1 minute ago', '2 minutes ago', '3 hours ago', '2 days ago'. `now`: `rt::date_now()`.
pub fn ago_text(at: &str, now: i64) -> String {
    let Some(then) = date_parse(at) else {
        return String::new();
    };
    // Never negative, so the integer divisions below round down as Math.floor did.
    let minutes = now.saturating_sub(then.timestamp_millis()).max(0) / 60_000;
    if minutes < 1 {
        return t("settingsSystem.memory.ago.justNow");
    }
    if minutes < 60 {
        return tv(
            "settingsSystem.memory.ago.minutes",
            translate_vars! { "count" => minutes },
        );
    }
    let hours = minutes / 60;
    if hours < 24 {
        return tv(
            "settingsSystem.memory.ago.hours",
            translate_vars! { "count" => hours },
        );
    }
    tv(
        "settingsSystem.memory.ago.days",
        translate_vars! { "count" => hours / 24 },
    )
}

/// What a pass did: "Freed 1.8 GB in 5 s" (the time only when the cleanup took a second or more and it is known), or
/// that it freed nothing, or why it did not run.
pub fn pass_text(last: &MemoryPassResult) -> String {
    if let Some(error) = last.error.as_deref().filter(|error| !error.is_empty()) {
        return error.to_string();
    }
    if last.freed_mb < 1.0 {
        return t("settingsSystem.memory.pass.nothing");
    }
    // Under a second says nothing (999 ms must not read "in 1 s"); from there on, the nearest second.
    let seconds = last
        .duration_ms
        .filter(|ms| *ms >= 1000)
        .map(|ms| js_round(ms as f64 / 1000.0) as i64);
    let size = format_megabytes(Some(last.freed_mb));
    match seconds {
        Some(seconds) => tv(
            "settingsSystem.memory.pass.freedIn",
            translate_vars! { "size" => size, "seconds" => seconds },
        ),
        None => tv(
            "settingsSystem.memory.pass.freed",
            translate_vars! { "size" => size },
        ),
    }
}

/// "Freed 1.8 GB in 5 s · 2 minutes ago" (the last pass of this run), or what the button does before the first.
pub fn memory_result_line(status: Option<&MemoryStatus>, now: i64) -> String {
    let Some(status) = status else {
        return t("settingsSystem.memory.result.checking");
    };
    if status.running {
        return t("settingsSystem.memory.result.running");
    }
    let Some(last) = &status.last else {
        return t("settingsSystem.memory.result.idle");
    };
    let ago = ago_text(&last.at, now);
    let result = pass_text(last);
    if ago.is_empty() {
        return result;
    }
    tv(
        "settingsSystem.memory.result.withAgo",
        translate_vars! { "result" => result, "ago" => ago },
    )
}

/// Why the system-wide part is not there; `None` when it is (nothing to say).
pub fn memory_tier_hint(tier: Option<MemorySystemTier>) -> Option<String> {
    let key = match tier? {
        MemorySystemTier::Missing => "settingsSystem.memory.tier.missing",
        // The row's button reads Update with "Set watts" on and Install with it off.
        MemorySystemTier::Outdated => "settingsSystem.memory.tier.outdated",
        MemorySystemTier::NotAnswering => "settingsSystem.memory.tier.notAnswering",
        MemorySystemTier::Unavailable => "settingsSystem.memory.tier.unavailable",
        MemorySystemTier::Ready | MemorySystemTier::Unknown => return None,
    };
    Some(t(key))
}
