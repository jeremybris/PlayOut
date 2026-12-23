//! The Steam achievements scan's answers, shared between a host and its paired clients (POST /v1/steam-achievements): a
//! game one PC read from Steam (its unlocked / total, or Steam's "no achievements") is taken by the other PCs, so they
//! need not ask Steam for it. That matters most for a Steam account read with a Web API key, one game per request
//! (achievements/steam.rs), where a large library's first pass takes a while.
//!
//! Both directions in one request, like the other syncs: the client sends its answers newer than those it sent the host
//! before, and the host answers with its own newer than the last answer the client took. A Steam game has the same id on
//! every PC (`steam:<app id>`), so no matching is needed; each side takes only games it has, read by the same app id,
//! and only answers newer than its own (achievements_service.rs take_steam_reads).
//!
//! Counts belong to an account: they cross only when both PCs read the same Steam account (SteamID64). Steam's "no
//! achievements" is no account's, so it always crosses.

use serde_json::Value;

use super::favorites_sync::MAX_FUTURE_MS;
use crate::achievements::achievements_service::{SteamRead, SteamReadKind};

/// Most answers in one message (a large Steam library has a few thousand games).
pub const MAX_STEAM_READS: usize = 20_000;
/// Largest POST /v1/steam-achievements body (the host's request cap).
pub const MAX_STEAM_ACHIEVEMENTS_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Clock differences below this are the request's own timing: ignored.
const MIN_SKEW_MS: i64 = 1000;
/// A count no game reaches.
const MAX_COUNT: i64 = 100_000;

/// A whole number from `min` to `max`, however it is written (`3`, `3.0`).
pub(super) fn whole_number(value: &Value, min: i64, max: i64) -> Option<i64> {
    let number = value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0)
            .map(|n| n as i64)
    })?;
    (min..=max).contains(&number).then_some(number)
}

/// An optional whole number: `Some(None)` when it is absent, `None` when it is there but not one (the entry is
/// unreadable, a `null` included).
pub(super) fn optional_whole_number(
    value: Option<&Value>,
    min: i64,
    max: i64,
) -> Option<Option<i64>> {
    match value {
        None => Some(None),
        Some(value) => whole_number(value, min, max).map(Some),
    }
}

/// A sender's time (ms, not negative) on this PC's clock, `shift` being the sender's clock minus this PC's: a time
/// ahead of this PC's clock is now, `None` when it is too far ahead or no time at all.
pub(super) fn local_time(value: Option<&Value>, now: i64, shift: i64) -> Option<i64> {
    let at = value?.as_f64().filter(|at| at.is_finite() && *at >= 0.0)?;
    let at = at - shift as f64;
    if at > now.saturating_add(MAX_FUTURE_MS) as f64 {
        return None;
    }
    // Times are whole milliseconds; a fraction (never sent) is dropped.
    Some((at.min(now as f64) as i64).max(0))
}

/// The clock difference to correct for: none below MIN_SKEW_MS.
pub(super) fn shift_of(skew_ms: i64) -> i64 {
    if skew_ms.saturating_abs() >= MIN_SKEW_MS {
        skew_ms
    } else {
        0
    }
}

/// A SteamID64 as either side sends it: 17 digits, else none.
pub fn parse_steam_id(raw: &Value) -> Option<String> {
    raw.as_str()
        .filter(|id| id.len() == 17 && id.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_string)
}

/// Whether counts may cross: both PCs read the same Steam account.
pub fn same_steam_account(mine: Option<&str>, theirs: Option<&str>) -> bool {
    match (mine, theirs) {
        (Some(mine), Some(theirs)) => !mine.is_empty() && mine == theirs,
        _ => false,
    }
}

/// `^steam:\d{1,10}$`.
fn is_steam_game_id(id: &str) -> bool {
    id.strip_prefix("steam:")
        .is_some_and(|app| (1..=10).contains(&app.len()) && app.bytes().all(|b| b.is_ascii_digit()))
}

/// One answer, `None` when it is unreadable.
fn parse_read(item: &Value, now: i64, shift: i64) -> Option<SteamRead> {
    let item = item.as_object()?;
    let game_id = item
        .get("gameId")?
        .as_str()
        .filter(|id| is_steam_game_id(id))?;
    let app_id = whole_number(item.get("appId")?, 1, 10_000_000_000)?;
    let kind: SteamReadKind = item.get("kind")?.as_str()?.parse().ok()?;
    let unlocked = optional_whole_number(item.get("unlocked"), 0, MAX_COUNT)?;
    let total = optional_whole_number(item.get("total"), 1, MAX_COUNT)?;
    if game_id != format!("steam:{app_id}") {
        return None;
    }
    let counts = kind == SteamReadKind::Counts;
    if counts && total.is_none_or(|total| unlocked.unwrap_or(0) > total) {
        return None;
    }
    let at = local_time(item.get("at"), now, shift)?;
    Some(SteamRead {
        game_id: game_id.to_string(),
        app_id,
        at,
        kind,
        unlocked: counts.then(|| unlocked.unwrap_or(0)),
        total: total.filter(|_| counts),
    })
}

/// Another PC's answers from its message, their times on this PC's clock (`skew_ms`: their clock minus this PC's; a
/// time ahead of this PC's clock is now). Unreadable answers are left out (counts without a total, more unlocked than
/// total, an id that does not name its app id); `None` when it is not a list.
pub fn parse_steam_reads(raw: &Value, now: i64, skew_ms: i64) -> Option<Vec<SteamRead>> {
    let shift = shift_of(skew_ms);
    Some(
        raw.as_array()?
            .iter()
            .take(MAX_STEAM_READS)
            .filter_map(|item| parse_read(item, now, shift))
            .collect(),
    )
}

/// The answers to send to a PC: only Steam games (`steam:` ids, the same on every PC), at most MAX_STEAM_READS (newest
/// first), and only "no achievements" when the two PCs read different Steam accounts (or either reads none).
pub fn steam_reads_to_send(reads: &[SteamRead], same_account: bool) -> Vec<SteamRead> {
    let mut out: Vec<SteamRead> = reads
        .iter()
        .filter(|r| {
            r.game_id == format!("steam:{}", r.app_id)
                && (same_account || r.kind == SteamReadKind::None)
        })
        .cloned()
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.at));
    out.truncate(MAX_STEAM_READS);
    out
}
