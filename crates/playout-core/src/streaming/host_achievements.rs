// Achievements of a paired host's games. A game both PCs have needs nothing here: the host shares its Steam and
// RetroAchievements logins (host_logins.rs), so this PC reads the same accounts. A host-only game is not in this PC's
// library, so its achievements come from the host: a summary (unlocked / total) in the host's offer
// (remote_library.rs host_offer, `achievements`), and the full list over `GET /v1/achievements/:gameId`, which the
// host answers from its achievements service. Both arrive over the network, so they are checked here before use.

use std::collections::HashSet;

use playout_shared::types::{AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::achievements::gog::js::{is_https, is_js_space, js_date_parse, js_slice_start};

/// The host's answer to `GET /v1/achievements/:gameId` is read up to this size.
pub const MAX_ACHIEVEMENTS_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Achievements of one game taken at most (the largest Steam games have a few thousand).
pub const MAX_ACHIEVEMENTS: usize = 10_000;
/// A count no game reaches: a larger one is a broken answer.
const MAX_COUNT: i64 = 100_000;

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Text of the host's list: cut to this length (a name, a description).
fn text(v: Option<&Value>, max: usize) -> Option<String> {
    v?.as_str().map(|s| js_slice_start(s, max).to_string())
}

/// Only web addresses, as this PC's own lists have (Steam's and RetroAchievements' images and pages).
fn web_url(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    // /^https:\/\/[^\s]+$/i, of at most 2048 characters.
    let ok = is_https(s)
        && s.len() > "https://".len()
        && !s.contains(is_js_space)
        && utf16_len(s) <= 2048;
    ok.then(|| s.to_string())
}

/// A whole number from 0 to MAX_COUNT (`3.0` is one, as in JavaScript).
fn count(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_f64()?;
    (n.fract() == 0.0 && (0.0..=MAX_COUNT as f64).contains(&n)).then_some(n as i64)
}

fn boolean(v: Option<&Value>) -> Option<bool> {
    v?.as_bool()
}

/// A date `Date.parse` reads, of at most 40 characters.
fn date(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    (utf16_len(s) <= 40 && js_date_parse(s).is_some()).then(|| s.to_string())
}

/// One entry of the list; None when a field it needs is broken. A broken optional field is left out, the entry is kept.
fn entry(raw: &Value) -> Option<AchievementsInfoListItem> {
    let raw = raw.as_object()?;
    let id = raw.get("id")?.as_str()?;
    if id.is_empty() || utf16_len(id) > 256 {
        return None;
    }
    Some(AchievementsInfoListItem {
        id: id.to_string(),
        name: text(raw.get("name"), 300)?,
        description: text(raw.get("description"), 1000),
        unlocked: boolean(raw.get("unlocked"))?,
        unlocked_at: date(raw.get("unlockedAt")),
        icon: web_url(raw.get("icon")),
        hidden: boolean(raw.get("hidden")),
        points: count(raw.get("points")),
        hardcore: boolean(raw.get("hardcore")),
    })
}

fn points(raw: &Map<String, Value>) -> Option<AchievementsInfoPoints> {
    let raw = raw.get("points")?.as_object()?;
    let points = AchievementsInfoPoints {
        earned: count(raw.get("earned"))?,
        total: count(raw.get("total"))?,
    };
    (points.earned <= points.total).then_some(points)
}

/// A host's achievements list as received, checked: None when it is not a list (the host has none, or a broken
/// answer). Broken entries are left out; counts are kept within the list's size.
pub fn sanitize_achievements_info<'a>(
    raw: impl Into<Option<&'a Value>>,
) -> Option<AchievementsInfo> {
    let raw = raw.into()?.as_object()?;
    let given_total = count(raw.get("total"))?;
    let given_unlocked = count(raw.get("unlocked"))?;
    let items = raw.get("list")?.as_array()?;
    if items.len() > MAX_ACHIEVEMENTS {
        return None;
    }
    let mut seen = HashSet::new();
    let list: Vec<AchievementsInfoListItem> = items
        .iter()
        .filter_map(entry)
        .filter(|a| seen.insert(a.id.clone()))
        .collect();
    let total = given_total.max(list.len() as i64);
    Some(AchievementsInfo {
        provider: raw
            .get("provider")
            .and_then(Value::as_str)
            .and_then(|p| p.parse().ok()),
        total,
        unlocked: given_unlocked.min(total),
        points: points(raw),
        url: web_url(raw.get("url")),
        list,
    })
}

/// A game's achievements in the host's offer: unlocked of total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AchievementsSummary {
    pub unlocked: i64,
    pub total: i64,
}

/// A game's summary in the host's offer: unlocked of total, or None when unusable (or no achievements).
pub fn sanitize_achievements_summary<'a>(
    raw: impl Into<Option<&'a Value>>,
) -> Option<AchievementsSummary> {
    let raw = raw.into()?;
    let unlocked = count(raw.get("unlocked"))?;
    let total = count(raw.get("total"))?;
    (total != 0 && unlocked <= total).then_some(AchievementsSummary { unlocked, total })
}
