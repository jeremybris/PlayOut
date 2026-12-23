// RetroAchievements Web API client (https://api-docs.retroachievements.org): the account check, the per-console
// game lists that map ROM hashes to games, the user's progress across every game, and one game's achievements.
// Every call needs the user's own Web API key (`y`); it is never logged (redactSecrets masks `y=` and `z=`).

use std::cmp::Ordering;
use std::sync::LazyLock;

use parking_lot::RwLock;
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, AchievementsInfoPoints, AchievementsProvider,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::i18n::t_main;
use crate::scrapers::http::HttpOptions;

use super::gog::js::{
    js_date_parse, js_number, js_number_field, js_string, js_trim, to_iso_string,
};
use super::gog::transport::{self, Request, TakeFn};

pub const RA_SITE: &str = "https://retroachievements.org";
pub const RA_API: &str = "https://retroachievements.org/API";
pub const RA_MEDIA: &str = "https://media.retroachievements.org";
/// Where a signed-in user finds their Web API key.
pub const RA_KEY_URL: &str = "https://retroachievements.org/settings";

// RetroAchievements does not publish a number; every client of one key shares the limit, so stay well below it.
static LIMITER: LazyLock<TakeFn> = LazyLock::new(|| transport::rate_limiter(3.0, 3.0));
fn default_request() -> HttpOptions {
    transport::paced_options(20_000, 1, None)
}

static USER_AGENT: LazyLock<RwLock<String>> = LazyLock::new(|| RwLock::new("PlayOut".to_string()));

/// The options of [`configure_retro_achievements`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureRetroAchievementsOptions {
    pub user_agent: String,
}

/// RetroAchievements asks every client to identify itself; set once at startup (`PlayOut/<version>`).
pub fn configure_retro_achievements(options: ConfigureRetroAchievementsOptions) {
    *USER_AGENT.write() = options.user_agent;
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaCredentials {
    pub username: String,
    pub api_key: String,
}

impl std::fmt::Debug for RaCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never logged: the Web API key is masked.
        f.debug_struct("RaCredentials")
            .field("username", &self.username)
            .field("api_key", &"***")
            .finish()
    }
}

pub fn ra_ready(creds: Option<&RaCredentials>) -> bool {
    creds.is_some_and(|c| !js_trim(&c.username).is_empty() && !js_trim(&c.api_key).is_empty())
}

/// RetroAchievements refused the key (HTTP 401 / 403, or its "Unauthenticated." body).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RaAuthError {
    pub message: String,
}

impl RaAuthError {
    pub fn new() -> Self {
        RaAuthError {
            message: t_main("mainApp.ra.credentialsRejected", None),
        }
    }
}

impl Default for RaAuthError {
    fn default() -> Self {
        Self::new()
    }
}

static UNAUTHENTICATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)unauthenticated|unauthorized").expect("a valid pattern"));

/// True for RetroAchievements' refusal of the key, whatever status carried it.
pub fn is_ra_auth_failure(err: &anyhow::Error) -> bool {
    if err.downcast_ref::<RaAuthError>().is_some() {
        return true;
    }
    let Some(status) = transport::http_status(err) else {
        return false;
    };
    if status == 401 || status == 419 {
        return true;
    }
    status == 403 && UNAUTHENTICATED.is_match(&transport::http_body(err).unwrap_or_default())
}

/// How one call goes out.
#[derive(Default)]
pub struct CallOptions {
    /// Skip the shared limiter (the credential check: one request per edit, never queued behind a sync).
    pub direct: Option<bool>,
    pub http: Option<HttpOptions>,
}

async fn call(
    endpoint: &str,
    creds: &RaCredentials,
    params: &[(&str, String)],
    options: CallOptions,
) -> anyhow::Result<Value> {
    if !options.direct.unwrap_or(false) {
        (**LIMITER)().await;
    }
    // PORT-NOTE: scrapers/http.ts buildUrl written out (every value here is defined): URL + searchParams.set per
    // parameter, then the username and key last, as in `{ ...params, z, y }`.
    let mut url = url::Url::parse(&format!("{RA_API}/{endpoint}"))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
        query.append_pair("z", js_trim(&creds.username));
        query.append_pair("y", js_trim(&creds.api_key));
    }
    let user_agent = USER_AGENT.read().clone();
    let answer = transport::json(
        url.as_str(),
        Request::get(vec![
            ("User-Agent", user_agent),
            ("Accept", "application/json".to_string()),
        ]),
        options.http.unwrap_or_else(default_request),
    )
    .await;
    match answer {
        Ok(body) => {
            // The refusal also comes back as a 200 on some paths: { message: "Unauthenticated.", errors: [...] }.
            if let Some(b) = body.as_object() {
                if b.get("message").and_then(Value::as_str) == Some("Unauthenticated.")
                    || (b.get("errors").is_some_and(Value::is_array) && !b.contains_key("ID"))
                {
                    return Err(RaAuthError::new().into());
                }
            }
            Ok(body)
        }
        Err(err) => {
            if is_ra_auth_failure(&err) {
                return Err(RaAuthError::new().into());
            }
            Err(err)
        }
    }
}

/// `Number(field) || 0`, as a whole number.
fn number_or_zero(v: Option<&Value>) -> i64 {
    let n = js_number_field(v);
    if n.is_nan() {
        0
    } else {
        n as i64
    }
}

/// `Number(field)` when it is a whole number above zero (an id).
fn positive_integer(v: Option<&Value>) -> Option<i64> {
    let n = js_number_field(v);
    if n.is_finite() && n == n.trunc() && n > 0.0 && n <= i64::MAX as f64 {
        Some(n as i64)
    } else {
        None
    }
}

/// A field that is a non-empty string.
fn non_empty_str<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

static EMPTY_ROW: LazyLock<Map<String, Value>> = LazyLock::new(Map::new);

/// A row of an answer as an object; anything else has none of the fields.
fn row_of(v: &Value) -> &Map<String, Value> {
    v.as_object().unwrap_or(&EMPTY_ROW)
}

// ---------------------------------------------------------------------------
// Account
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaProfile {
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub points: i64,
    pub softcore_points: i64,
}

/// The user's profile; `None` when RetroAchievements has no user by that name. Throws RaAuthError for a bad key.
pub async fn ra_profile(
    creds: &RaCredentials,
    options: CallOptions,
) -> anyhow::Result<Option<RaProfile>> {
    let body = match call(
        "API_GetUserProfile.php",
        creds,
        &[("u", js_trim(&creds.username).to_string())],
        options,
    )
    .await
    {
        Ok(body) => body,
        Err(err) => {
            if transport::http_status(&err) == Some(404) {
                return Ok(None);
            }
            return Err(err);
        }
    };
    let Some(body) = body.as_object() else {
        return Ok(None);
    };
    let Some(user) = non_empty_str(body, "User") else {
        return Ok(None);
    };
    Ok(Some(RaProfile {
        user: user.to_string(),
        avatar: non_empty_str(body, "UserPic").map(media_url),
        points: number_or_zero(body.get("TotalPoints")),
        softcore_points: number_or_zero(body.get("TotalSoftcorePoints")),
    }))
}

// ---------------------------------------------------------------------------
// Games
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaGame {
    pub id: i64,
    pub title: String,
    pub console_id: u32,
    pub achievements: i64,
    pub points: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Lower-case MD5s of every ROM RetroAchievements recognises for the game.
    pub hashes: Vec<String>,
}

/// Every game of a console that has achievements, with its ROM hashes. Large for some consoles: cache it.
pub async fn ra_game_list(console_id: u32, creds: &RaCredentials) -> anyhow::Result<Vec<RaGame>> {
    let rows = call(
        "API_GetGameList.php",
        creds,
        &[
            ("i", console_id.to_string()),
            ("f", "1".to_string()),
            ("h", "1".to_string()),
        ],
        CallOptions {
            direct: None,
            http: Some(transport::paced_options(60_000, 2, None)),
        },
    )
    .await?;
    let Some(rows) = rows.as_array() else {
        return Ok(Vec::new());
    };
    let mut out: Vec<RaGame> = Vec::new();
    for r in rows {
        let r = row_of(r);
        let Some(id) = positive_integer(r.get("ID")) else {
            continue;
        };
        let Some(title) = r.get("Title").and_then(Value::as_str) else {
            continue;
        };
        let console = js_number_field(r.get("ConsoleID"));
        out.push(RaGame {
            id,
            title: title.to_string(),
            // `Number(r.ConsoleID) || consoleId`
            console_id: if console.is_nan() || console == 0.0 {
                console_id
            } else {
                console as u32
            },
            achievements: number_or_zero(r.get("NumAchievements")),
            points: number_or_zero(r.get("Points")),
            icon: non_empty_str(r, "ImageIcon").map(media_url),
            hashes: r
                .get("Hashes")
                .and_then(Value::as_array)
                .map(|hashes| {
                    hashes
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_lowercase)
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaProgress {
    pub game_id: i64,
    pub unlocked: i64,
    pub unlocked_hardcore: i64,
    pub total: i64,
}

const COMPLETION_PAGE: i64 = 500;

/// The user's progress on every game they have played, paged 500 at a time.
pub async fn ra_completion_progress(creds: &RaCredentials) -> anyhow::Result<Vec<RaProgress>> {
    let mut out: Vec<RaProgress> = Vec::new();
    let mut offset: i64 = 0;
    while offset < 100_000 {
        let page = call(
            "API_GetUserCompletionProgress.php",
            creds,
            &[
                ("u", js_trim(&creds.username).to_string()),
                ("c", COMPLETION_PAGE.to_string()),
                ("o", offset.to_string()),
            ],
            CallOptions::default(),
        )
        .await?;
        let empty = Vec::new();
        let results = page
            .get("Results")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for r in results {
            let r = row_of(r);
            let Some(game_id) = positive_integer(r.get("GameID")) else {
                continue;
            };
            let softcore = number_or_zero(r.get("NumAwarded"));
            let hardcore = number_or_zero(r.get("NumAwardedHardcore"));
            out.push(RaProgress {
                game_id,
                // NumAwarded counts every unlock, hardcore ones included; keep the larger in case a server counts apart.
                unlocked: softcore.max(hardcore),
                unlocked_hardcore: hardcore,
                total: number_or_zero(r.get("MaxPossible")),
            });
        }
        let total = number_or_zero(page.get("Total"));
        if results.is_empty() || offset + results.len() as i64 >= total {
            break;
        }
        offset += COMPLETION_PAGE;
    }
    Ok(out)
}

/// A game the user played lately (on any device), with their progress in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RaRecentGame {
    pub game_id: i64,
    pub unlocked: i64,
    pub unlocked_hardcore: i64,
    pub total: i64,
    /// When they last played it (ISO); `None` when unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_played: Option<String>,
}

/// RetroAchievements answers at most this many recently played games per request.
pub const RA_RECENT_MAX: i64 = 50;

/// The games the user played most recently, newest first (one request): play on any device (RetroArch on a handheld,
/// another PC) shows up here, so the counts of every recognised ROM played lately can be refreshed at once.
pub async fn ra_recently_played(
    creds: &RaCredentials,
    count: Option<i64>,
) -> anyhow::Result<Vec<RaRecentGame>> {
    let count = count.unwrap_or(RA_RECENT_MAX);
    let rows = call(
        "API_GetUserRecentlyPlayedGames.php",
        creds,
        &[
            ("u", js_trim(&creds.username).to_string()),
            ("c", RA_RECENT_MAX.min(count).max(1).to_string()),
        ],
        CallOptions::default(),
    )
    .await?;
    let Some(rows) = rows.as_array() else {
        return Ok(Vec::new());
    };
    let mut out: Vec<RaRecentGame> = Vec::new();
    for r in rows {
        let r = row_of(r);
        let Some(game_id) = positive_integer(r.get("GameID")) else {
            continue;
        };
        let softcore = number_or_zero(r.get("NumAchieved"));
        let hardcore = number_or_zero(r.get("NumAchievedHardcore"));
        out.push(RaRecentGame {
            game_id,
            unlocked: softcore.max(hardcore),
            unlocked_hardcore: hardcore,
            total: number_or_zero(r.get("NumPossibleAchievements")),
            last_played: ra_date(r.get("LastPlayed")),
        });
    }
    Ok(out)
}

/// "YYYY-MM-DD HH:MM:SS" (UTC) to ISO; `None` when absent or unreadable.
fn ra_date(text: Option<&Value>) -> Option<String> {
    let text = text.and_then(Value::as_str).filter(|t| !t.is_empty())?;
    // `${text.trim().replace(' ', 'T')}Z`: the first space only.
    let stamp = format!("{}Z", js_trim(text).replacen(' ', "T", 1));
    js_date_parse(&stamp).map(|date| to_iso_string(&date))
}

/// `Object.values`: the properties whose names are array indices come first, in ascending order, then the others in
/// the order they were written.
fn object_values(map: &Map<String, Value>) -> Vec<&Value> {
    let index_of = |key: &str| -> Option<u32> {
        let canonical = key == "0" || (!key.starts_with('0') && !key.is_empty());
        if !canonical || !key.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        key.parse::<u32>().ok().filter(|n| *n < u32::MAX)
    };
    let mut indexed: Vec<(u32, &Value)> = Vec::new();
    let mut named: Vec<&Value> = Vec::new();
    for (key, value) in map {
        match index_of(key) {
            Some(index) => indexed.push((index, value)),
            None => named.push(value),
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    indexed
        .into_iter()
        .map(|(_, value)| value)
        .chain(named)
        .collect()
}

/// `a.field ?? 0`, as a number.
// PORT-NOTE: a value that is no number sorts as 0. In JavaScript it makes the comparisons with that one row NaN, which
// leaves the order to the sort's internals; Rust's sort may panic on a comparator that contradicts itself.
fn number_or_default(row: &Map<String, Value>, key: &str) -> f64 {
    match row.get(key) {
        None | Some(Value::Null) => 0.0,
        Some(v) => Some(js_number(v)).filter(|n| !n.is_nan()).unwrap_or(0.0),
    }
}

/// `(a.DisplayOrder ?? 0) - (b.DisplayOrder ?? 0) || (a.ID ?? 0) - (b.ID ?? 0)` as a sort comparator.
fn display_order(a: &Map<String, Value>, b: &Map<String, Value>) -> Ordering {
    let by_order = number_or_default(a, "DisplayOrder") - number_or_default(b, "DisplayOrder");
    let diff = if by_order != 0.0 && !by_order.is_nan() {
        by_order
    } else {
        number_or_default(a, "ID") - number_or_default(b, "ID")
    };
    if diff < 0.0 {
        Ordering::Less
    } else if diff > 0.0 {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// One game's achievements with the user's unlocks; `None` when the game has none.
pub async fn ra_game_progress(
    game_id: i64,
    creds: &RaCredentials,
) -> anyhow::Result<Option<AchievementsInfo>> {
    let body = call(
        "API_GetGameInfoAndUserProgress.php",
        creds,
        &[
            ("g", game_id.to_string()),
            ("u", js_trim(&creds.username).to_string()),
        ],
        CallOptions::default(),
    )
    .await?;
    // PHP encodes an empty map as [].
    let mut achievements: Vec<&Map<String, Value>> = body
        .get("Achievements")
        .and_then(Value::as_object)
        .map(|map| object_values(map).into_iter().map(row_of).collect())
        .unwrap_or_default();
    if achievements.is_empty() {
        return Ok(None);
    }
    // Stable, as Array.prototype.sort.
    achievements.sort_by(|a, b| display_order(a, b));
    let mut earned: i64 = 0;
    let mut possible: i64 = 0;
    let list: Vec<AchievementsInfoListItem> = achievements
        .into_iter()
        .map(|a| {
            let hardcore_at = ra_date(a.get("DateEarnedHardcore"));
            let unlocked_at = hardcore_at.clone().or_else(|| ra_date(a.get("DateEarned")));
            let unlocked = unlocked_at.is_some();
            let points = number_or_zero(a.get("Points"));
            possible += points;
            if unlocked {
                earned += points;
            }
            let trimmed = |key: &str| -> Option<String> {
                a.get(key)
                    .and_then(Value::as_str)
                    .map(js_trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let badge = trimmed("BadgeName");
            // `String(a.ID ?? a.Title ?? '')`
            let id = match (a.get("ID"), a.get("Title")) {
                (Some(id), _) if !id.is_null() => js_string(id),
                (_, Some(title)) if !title.is_null() => js_string(title),
                _ => String::new(),
            };
            AchievementsInfoListItem {
                id,
                name: trimmed("Title").unwrap_or_else(|| "Achievement".to_string()),
                description: trimmed("Description"),
                unlocked,
                unlocked_at,
                icon: badge.map(|badge| {
                    format!(
                        "{RA_MEDIA}/Badge/{badge}{}.png",
                        if unlocked { "" } else { "_lock" }
                    )
                }),
                hidden: None,
                points: Some(points),
                hardcore: if hardcore_at.is_some() {
                    Some(true)
                } else {
                    None
                },
            }
        })
        .collect();
    Ok(Some(AchievementsInfo {
        provider: Some(AchievementsProvider::Retroachievements),
        total: list.len() as i64,
        unlocked: list.iter().filter(|a| a.unlocked).count() as i64,
        points: Some(AchievementsInfoPoints {
            earned,
            total: possible,
        }),
        url: Some(format!("{RA_SITE}/game/{game_id}")),
        list,
    }))
}

/// RetroAchievements returns image paths ("/Images/012345.png", "/UserPic/Name.png"); the media host serves them.
pub fn media_url(path: &str) -> String {
    let lower = path.as_bytes();
    let has_scheme = |scheme: &[u8]| {
        lower.len() >= scheme.len() && lower[..scheme.len()].eq_ignore_ascii_case(scheme)
    };
    if has_scheme(b"http://") || has_scheme(b"https://") {
        return path.to_string();
    }
    format!(
        "{RA_MEDIA}{}{path}",
        if path.starts_with('/') { "" } else { "/" }
    )
}
