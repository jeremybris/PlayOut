// Steam achievements without a Web API key. Signing in to Steam (Library > Settings) gives PlayOut a web
// access token, which the ISteamUserStats interface refuses ("Required parameter 'key' is missing"); the
// IPlayerService interface takes it. GetAchievementsProgress answers unlocked / total for many games in one call
// (the library pass), GetGameAchievements lists a game's achievements without any credential, and the player's
// unlocks come from GetTopAchievementsForGames, or from the public profile's stats page when that list is short.

use std::collections::HashMap;

use chrono::{DateTime, SecondsFormat};
use indexmap::IndexMap;
use playout_shared::types::{AchievementsInfo, AchievementsInfoListItem, AchievementsProvider};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::gog::js::js_trim;
use crate::i18n::t_main;
use crate::scrapers::http::{http_json, http_text, HttpError, HttpOptions, RequestInit};
use crate::scrapers::steam_store::{
    steam_achievements, steam_store_achievement_total, WEB_API, WEB_API_LIMITER,
};

const ICON_BASE: &str = "https://cdn.cloudflare.steamstatic.com/steamcommunity/public/images/apps";
const COMMUNITY: &str = "https://steamcommunity.com/profiles";
/// Apps per GetAchievementsProgress call.
pub const PROGRESS_BATCH: usize = 100;

/// The options of every Web API request here (TS: `REQUEST`).
fn request_options() -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(20_000),
        retries: Some(1),
        ..Default::default()
    }
}

/// A Settings > Metadata Web API key and the account it reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteamKeyCredential {
    pub steam_id64: String,
    pub key: String,
}

/// The web access token of the signed-in Steam account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteamTokenCredential {
    pub steam_id64: String,
    pub access_token: String,
}

/// The Settings > Metadata Web API key, or the token of the signed-in Steam account
/// (TS: `{ steamId64, key } | { steamId64, accessToken }`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SteamCredential {
    Key(SteamKeyCredential),
    Token(SteamTokenCredential),
}

impl SteamCredential {
    pub fn steam_id64(&self) -> &str {
        match self {
            SteamCredential::Key(credential) => &credential.steam_id64,
            SteamCredential::Token(credential) => &credential.steam_id64,
        }
    }
}

impl From<SteamKeyCredential> for SteamCredential {
    fn from(credential: SteamKeyCredential) -> Self {
        SteamCredential::Key(credential)
    }
}

impl From<SteamTokenCredential> for SteamCredential {
    fn from(credential: SteamTokenCredential) -> Self {
        SteamCredential::Token(credential)
    }
}

/// Steam refused the credential (an expired access token, a revoked key).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct SteamAuthError {
    message: String,
}

impl SteamAuthError {
    pub fn new() -> Self {
        SteamAuthError {
            message: t_main("mainApp.steam.credentialRefused", None),
        }
    }
}

impl Default for SteamAuthError {
    fn default() -> Self {
        Self::new()
    }
}

fn is_auth_failure(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpError>().is_some_and(|http| {
        let status = http.status as i64;
        status == 401 || status == 403
    })
}

/// A refused credential becomes SteamAuthError; any other failure stays what it is.
fn auth_or(err: anyhow::Error) -> anyhow::Error {
    if is_auth_failure(&err) {
        SteamAuthError::new().into()
    } else {
        err
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SteamProgress {
    pub unlocked: i64,
    pub total: i64,
}

// --- Steam's answers, read the way JS read them ---------------------------------------
//
// The TS typed the answers as interfaces and read them with JS's leniency (`Number(row.appid)`, `d.internal_name &&`,
// `?? []`), so a field of another type never failed a whole answer. They are read from `serde_json::Value` here with
// the same leniency.

/// JS truthiness of a JSON value (an absent one is undefined: falsy).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// JS `Number(text)` for the texts an API sends: a decimal number, blank = 0, anything else NaN.
fn number_of_text(text: &str) -> f64 {
    let text = js_trim(text);
    if text.is_empty() {
        return 0.0;
    }
    match text {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let decimal = text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'));
    if decimal {
        text.parse::<f64>().unwrap_or(f64::NAN)
    } else {
        f64::NAN
    }
}

/// JS `Number(value)` of a JSON value (an absent one is undefined: NaN).
fn js_number(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => number_of_text(text),
        Some(Value::Array(_)) | Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number(value) || 0`, as a count.
fn count_of(value: Option<&Value>) -> i64 {
    let number = js_number(value);
    if number.is_nan() {
        0
    } else {
        number as i64
    }
}

/// `value ?? []` of a list field.
fn list_of(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_array)
        .map_or(&[], |list| list.as_slice())
}

fn text_of(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

// --- requests -------------------------------------------------------------------------

/// Append query parameters to a URL.
///
/// PORT-NOTE: the TS called the scrapers' `buildUrl`; the same URL is built here with the `url` crate
/// (`searchParams.set` on a URL without a query is an append).
fn web_api_url(path: &str, params: &[(&str, String)]) -> anyhow::Result<String> {
    let mut url = url::Url::parse(&format!("{WEB_API}{path}"))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            query.append_pair(key, value);
        }
    }
    Ok(url.to_string())
}

async fn get_json(url: &str) -> anyhow::Result<Value> {
    http_json::<Value>(url, None, Some(request_options())).await
}

/// The apps' ids of one GetAchievementsProgress call, as its form's body.
fn progress_form(batch: &[i64], credential: &SteamTokenCredential) -> String {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.append_pair("access_token", &credential.access_token);
    form.append_pair("steamid", &credential.steam_id64);
    form.append_pair("language", "english");
    for (index, app_id) in batch.iter().enumerate() {
        form.append_pair(&format!("appids[{index}]"), &app_id.to_string());
    }
    form.finish()
}

/// Unlocked / total for every app in `appIds`, PROGRESS_BATCH apps per request. An app without achievements comes
/// back with total 0 or not at all. Fails with SteamAuthError when Steam refuses the credential.
pub async fn steam_achievements_progress(
    app_ids: &[i64],
    credential: &SteamCredential,
) -> anyhow::Result<IndexMap<i64, SteamProgress>> {
    let credential = match credential {
        // GetAchievementsProgress takes only a signed-in user's access token: a Web API key is answered 401 there.
        SteamCredential::Key(credential) => {
            return steam_progress_with_key(app_ids, credential).await
        }
        SteamCredential::Token(credential) => credential,
    };
    let mut out: IndexMap<i64, SteamProgress> = IndexMap::new();
    for batch in app_ids.chunks(PROGRESS_BATCH) {
        let form = progress_form(batch, credential);
        WEB_API_LIMITER.take().await;
        let mut headers = IndexMap::new();
        headers.insert(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        );
        // This method only answers POST.
        let body = http_json::<Value>(
            &format!("{WEB_API}/IPlayerService/GetAchievementsProgress/v1/"),
            Some(RequestInit {
                method: Some("POST".to_string()),
                headers,
                body: Some(form.into()),
                ..Default::default()
            }),
            Some(request_options()),
        )
        .await
        .map_err(auth_or)?;
        let rows = list_of(
            body.get("response")
                .and_then(|response| response.get("achievement_progress")),
        );
        for row in rows {
            let app_id = js_number(row.get("appid"));
            if app_id.fract() != 0.0 || !app_id.is_finite() || app_id <= 0.0 {
                continue;
            }
            out.insert(
                app_id as i64,
                SteamProgress {
                    unlocked: count_of(row.get("unlocked")),
                    total: count_of(row.get("total")),
                },
            );
        }
    }
    Ok(out)
}

/// Apps per call of steamAchievementsProgress with a Web API key (one request each: a short step between stops).
pub const KEY_PROGRESS_BATCH: usize = 8;

/// Unlocked / total for each app with a Web API key: ISteamUserStats/GetPlayerAchievements, one request per app (the
/// key's only way; its list holds every achievement of the game, each with its unlocked flag). An app without
/// achievements ("Requested app has no stats", or an empty list) is left out, as GetAchievementsProgress leaves it.
/// Fails with SteamAuthError when Steam refuses the key (401, or a 403 that is not a game's own answer) or when the
/// profile's game details are private (403 "Profile is not public": no game can be read then); other failures are
/// passed on.
async fn steam_progress_with_key(
    app_ids: &[i64],
    credential: &SteamKeyCredential,
) -> anyhow::Result<IndexMap<i64, SteamProgress>> {
    let mut out: IndexMap<i64, SteamProgress> = IndexMap::new();
    for &app_id in app_ids {
        WEB_API_LIMITER.take().await;
        let url = web_api_url(
            "/ISteamUserStats/GetPlayerAchievements/v1/",
            &[
                ("key", credential.key.clone()),
                ("steamid", credential.steam_id64.clone()),
                ("appid", app_id.to_string()),
            ],
        )?;
        let body = match get_json(&url).await {
            Ok(body) => body,
            Err(err) => {
                if err
                    .downcast_ref::<HttpError>()
                    .is_some_and(|http| http.status as i64 == 400)
                {
                    continue;
                }
                return Err(auth_or(err));
            }
        };
        let stats = body.get("playerstats");
        if !truthy(stats) {
            continue;
        }
        let stats = stats.unwrap_or(&Value::Null);
        if stats.get("success") == Some(&Value::Bool(false)) {
            continue;
        }
        let list: Vec<&Value> = list_of(stats.get("achievements"))
            .iter()
            .filter(|achievement| truthy(achievement.get("apiname")))
            .collect();
        if list.is_empty() {
            continue;
        }
        let unlocked = list
            .iter()
            .filter(|achievement| {
                achievement
                    .get("achieved")
                    .and_then(Value::as_f64)
                    .is_some_and(|achieved| achieved == 1.0)
            })
            .count();
        out.insert(
            app_id,
            SteamProgress {
                unlocked: unlocked as i64,
                total: list.len() as i64,
            },
        );
    }
    Ok(out)
}

/// One achievement of GetGameAchievements' list, with an internal name and not archived.
struct AchievementDef {
    internal_name: String,
    localized_name: Option<String>,
    localized_desc: Option<String>,
    icon: Option<String>,
    icon_gray: Option<String>,
    hidden: bool,
}

/// The game's live achievements in GetGameAchievements' answer (`d.internal_name && !d.archived`).
fn live_defs(schema: &Value) -> Vec<AchievementDef> {
    let rows = list_of(
        schema
            .get("response")
            .and_then(|response| response.get("achievements")),
    );
    rows.iter()
        .filter(|row| truthy(row.get("internal_name")) && !truthy(row.get("archived")))
        .filter_map(|row| {
            let text = |key: &str| text_of(row.get(key)).map(str::to_string);
            Some(AchievementDef {
                internal_name: text("internal_name")?,
                localized_name: text("localized_name"),
                localized_desc: text("localized_desc"),
                icon: text("icon"),
                icon_gray: text("icon_gray"),
                hidden: row.get("hidden") == Some(&Value::Bool(true)),
            })
        })
        .collect()
}

/// A row of the public stats page (fast-xml-parser's object of an `<achievement>`).
#[derive(Debug, Default)]
struct CommunityAchievement {
    /// The `closed` attribute (`'@_closed'`).
    closed_attribute: Option<String>,
    /// A `<closed>` child, which goes before the attribute.
    closed: Option<String>,
    apiname: Option<String>,
    unlock_timestamp: Option<String>,
}

/// The stats page's `<achievement>` rows; None when the page has no `<playerstats>` or that holds an `<error>`.
///
/// PORT-NOTE: fast-xml-parser (`ignoreAttributes: false`) built an object and the TS read `playerstats.error` and
/// `playerstats.achievements.achievement` of it; the same elements are read here from quick-xml's events. Text and
/// CDATA are trimmed as that parser trimmed them. An API name stays the text it is: that parser made a number
/// of a numeric one ("007" became 7), which then matched no achievement.
fn parse_community_stats(xml: &str) -> Option<Vec<CommunityAchievement>> {
    let mut reader = Reader::from_str(xml);
    let mut stack: Vec<String> = Vec::new();
    let mut has_stats = false;
    let mut stats_has_content = false;
    let mut error = String::new();
    let mut rows: Vec<CommunityAchievement> = Vec::new();
    let mut row: Option<CommunityAchievement> = None;
    let mut text = String::new();

    fn in_row(stack: &[String]) -> bool {
        stack.len() == 3
            && stack[0] == "playerstats"
            && stack[1] == "achievements"
            && stack[2] == "achievement"
    }
    fn closed_of(start: &quick_xml::events::BytesStart<'_>) -> Option<String> {
        start
            .attributes()
            .flatten()
            .find(|attribute| attribute.key.as_ref() == b"closed")
            .map(|attribute| match attribute.unescape_value() {
                Ok(value) => value.into_owned(),
                Err(_) => String::from_utf8_lossy(&attribute.value).into_owned(),
            })
    }

    loop {
        let event = match reader.read_event() {
            Ok(event) => event,
            // What was read before the page broke off still counts, as with the lenient parser.
            Err(_) => break,
        };
        match event {
            Event::Start(start) => {
                let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
                if stack.is_empty() && name == "playerstats" {
                    has_stats = true;
                } else if !stack.is_empty() && stack[0] == "playerstats" {
                    stats_has_content = true;
                }
                if stack.len() == 2
                    && stack[0] == "playerstats"
                    && stack[1] == "achievements"
                    && name == "achievement"
                {
                    row = Some(CommunityAchievement {
                        closed_attribute: closed_of(&start),
                        ..Default::default()
                    });
                }
                stack.push(name);
                text.clear();
            }
            Event::Empty(start) => {
                let name = String::from_utf8_lossy(start.name().as_ref()).into_owned();
                if !stack.is_empty() && stack[0] == "playerstats" {
                    stats_has_content = true;
                }
                if stack.len() == 2
                    && stack[0] == "playerstats"
                    && stack[1] == "achievements"
                    && name == "achievement"
                {
                    rows.push(CommunityAchievement {
                        closed_attribute: closed_of(&start),
                        ..Default::default()
                    });
                } else if in_row(&stack) {
                    // An empty child is an empty text, not an absent one (`<closed/>` goes before the attribute).
                    if let Some(row) = row.as_mut() {
                        match name.as_str() {
                            "closed" => row.closed = Some(String::new()),
                            "apiname" => row.apiname = Some(String::new()),
                            "unlockTimestamp" => row.unlock_timestamp = Some(String::new()),
                            _ => {}
                        }
                    }
                }
            }
            Event::Text(content) => {
                match content.unescape() {
                    Ok(content) => text.push_str(&content),
                    Err(_) => text.push_str(&String::from_utf8_lossy(&content)),
                }
                if stack.len() == 1 && stack[0] == "playerstats" && !js_trim(&text).is_empty() {
                    stats_has_content = true;
                }
            }
            Event::CData(content) => {
                text.push_str(&String::from_utf8_lossy(&content.into_inner()));
            }
            Event::End(_) => {
                let Some(name) = stack.pop() else {
                    continue;
                };
                let value = js_trim(&text).to_string();
                text.clear();
                if stack.len() == 1 && stack[0] == "playerstats" && name == "error" {
                    error = value;
                } else if in_row(&stack) {
                    if let Some(row) = row.as_mut() {
                        match name.as_str() {
                            "closed" => row.closed = Some(value),
                            "apiname" => row.apiname = Some(value),
                            "unlockTimestamp" => row.unlock_timestamp = Some(value),
                            _ => {}
                        }
                    }
                } else if stack.len() == 2
                    && stack[0] == "playerstats"
                    && stack[1] == "achievements"
                    && name == "achievement"
                {
                    if let Some(row) = row.take() {
                        rows.push(row);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    // `!stats || stats.error`: an empty <playerstats/> is an empty text, and an error "0" the number 0 (both falsy).
    if !has_stats || !stats_has_content {
        return None;
    }
    if !error.is_empty() && number_of_text(&error) != 0.0 {
        return None;
    }
    Some(rows)
}

/// The achievements the public profile's stats page shows as earned, by API name, with unlock times.
async fn community_unlocks(
    app_id: i64,
    steam_id64: &str,
) -> anyhow::Result<Option<IndexMap<String, Option<f64>>>> {
    let xml = http_text(
        &format!("{COMMUNITY}/{steam_id64}/stats/{app_id}/achievements/?xml=1&l=english"),
        None,
        Some(HttpOptions {
            timeout_ms: Some(15_000),
            retries: Some(0),
            ..Default::default()
        }),
    )
    .await?;
    let Some(rows) = parse_community_stats(&xml) else {
        return Ok(None);
    };
    let mut out: IndexMap<String, Option<f64>> = IndexMap::new();
    for row in rows {
        let closed = row
            .closed
            .as_deref()
            .or(row.closed_attribute.as_deref())
            .unwrap_or("0");
        // fast-xml-parser reads a number of a tag's text ("01" is 1); an attribute stays the text it is.
        let closed = if row.closed.is_some() {
            number_of_text(closed) == 1.0
        } else {
            closed == "1"
        };
        let Some(apiname) = row.apiname.as_deref().filter(|name| !name.is_empty()) else {
            continue;
        };
        if !closed {
            continue;
        }
        let time = match row.unlock_timestamp.as_deref() {
            Some(text) => number_of_text(text),
            None => f64::NAN,
        };
        out.insert(
            apiname.to_lowercase(),
            (time.is_finite() && time > 0.0).then_some(time),
        );
    }
    Ok(Some(out))
}

/// `(icon ?? '').split('/').pop() ?? ''`.
fn file_of(icon: Option<&str>) -> &str {
    icon.unwrap_or("").rsplit('/').next().unwrap_or("")
}

/// `new Date(seconds * 1000).toISOString()`; None for a time no Date holds.
fn iso_of_seconds(seconds: f64) -> Option<String> {
    let millis = seconds * 1000.0;
    if !millis.is_finite() {
        return None;
    }
    DateTime::from_timestamp_millis(millis as i64)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// A game's achievements with the player's unlocks, read with the signed-in account's access token. None when the
/// game has no achievements. Fails with SteamAuthError when Steam refuses the token.
pub async fn steam_achievements_with_token(
    app_id: i64,
    credential: &SteamTokenCredential,
) -> anyhow::Result<Option<AchievementsInfo>> {
    WEB_API_LIMITER.take().await;
    let schema = get_json(&web_api_url(
        "/IPlayerService/GetGameAchievements/v1/",
        &[
            ("appid", app_id.to_string()),
            ("language", "english".to_string()),
        ],
    )?)
    .await?;
    let defs = live_defs(&schema);
    if defs.is_empty() {
        return Ok(None);
    }

    let progress =
        steam_achievements_progress(&[app_id], &SteamCredential::Token(credential.clone()))
            .await?
            .get(&app_id)
            .copied();
    // API name (lower case) -> when it was unlocked, where known.
    let mut unlocked: IndexMap<String, Option<f64>> = IndexMap::new();
    if let Some(progress) = progress.filter(|progress| progress.unlocked > 0) {
        WEB_API_LIMITER.take().await;
        let top = get_json(&web_api_url(
            "/IPlayerService/GetTopAchievementsForGames/v1/",
            &[
                ("access_token", credential.access_token.clone()),
                ("steamid", credential.steam_id64.clone()),
                ("language", "english".to_string()),
                ("max_achievements", defs.len().to_string()),
                ("appids[0]", app_id.to_string()),
            ],
        )?)
        .await
        .map_err(auth_or)?;
        let games = list_of(
            top.get("response")
                .and_then(|response| response.get("games")),
        );
        let earned = list_of(
            games
                .iter()
                .find(|game| js_number(game.get("appid")) == app_id as f64)
                .and_then(|game| game.get("achievements")),
        );
        let by_icon: HashMap<String, &AchievementDef> = defs
            .iter()
            .map(|def| (file_of(def.icon.as_deref()).to_lowercase(), def))
            .collect();
        let by_name: HashMap<String, &AchievementDef> = defs
            .iter()
            .map(|def| {
                let name = def
                    .localized_name
                    .as_deref()
                    .map(|name| js_trim(name).to_lowercase())
                    .unwrap_or_default();
                (name, def)
            })
            .collect();
        for achievement in earned {
            let icon = file_of(text_of(achievement.get("icon"))).to_lowercase();
            let name = text_of(achievement.get("name"))
                .map(|name| js_trim(name).to_lowercase())
                .unwrap_or_default();
            if let Some(def) = by_icon.get(&icon).or_else(|| by_name.get(&name)) {
                unlocked.insert(def.internal_name.to_lowercase(), None);
            }
        }
        // Steam may cap that list; the public stats page has every unlock (and its time) when the profile allows it.
        if (unlocked.len() as i64) < progress.unlocked {
            let community = community_unlocks(app_id, &credential.steam_id64)
                .await
                .ok()
                .flatten();
            if let Some(community) = community {
                for (name, time) in community {
                    unlocked.insert(name, time);
                }
            }
        }
    }

    let list: Vec<AchievementsInfoListItem> = defs
        .iter()
        .map(|def| {
            let name = &def.internal_name;
            let key = name.to_lowercase();
            let is_unlocked = unlocked.contains_key(&key);
            let time = unlocked.get(&key).copied().flatten();
            let icon = if is_unlocked {
                def.icon.as_deref()
            } else {
                def.icon_gray.as_deref().or(def.icon.as_deref())
            };
            let trimmed = |text: &Option<String>| {
                text.as_deref()
                    .map(js_trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
            };
            AchievementsInfoListItem {
                id: name.clone(),
                name: trimmed(&def.localized_name).unwrap_or_else(|| name.clone()),
                description: trimmed(&def.localized_desc),
                unlocked: is_unlocked,
                unlocked_at: time.filter(|time| *time != 0.0).and_then(iso_of_seconds),
                icon: icon
                    .filter(|icon| !icon.is_empty())
                    .map(|icon| format!("{ICON_BASE}/{app_id}/{}", file_of(Some(icon)))),
                hidden: Some(def.hidden),
                ..Default::default()
            }
        })
        .collect();
    let listed = list
        .iter()
        .filter(|achievement| achievement.unlocked)
        .count() as i64;
    let total = list.len() as i64;
    Ok(Some(AchievementsInfo {
        provider: Some(AchievementsProvider::Steam),
        total,
        // The list can be short of unlocks when Steam caps it and the profile is private; the count is still right.
        unlocked: listed.max(progress.map_or(0, |progress| progress.unlocked).min(total)),
        list,
        ..Default::default()
    }))
}

/// How many achievements Steam lists for the app (archived ones left out), read without any credential. A game with
/// achievements lists them in GetGameAchievements. That endpoint answers `{"response":{}}` both for an app without
/// achievements (Call of Duty: United Offensive, 2640) and for one it cannot resolve right now, so an empty list is
/// checked against the store page (appdetails `filters=achievements`): 0 only when the store also lists none, the
/// store's count when it lists some, and None when the store does not know the app (nothing can be said). Fails
/// when Steam cannot be asked (offline, a rate limit, an error status), which says nothing about the game.
pub async fn steam_achievement_count(app_id: i64) -> anyhow::Result<Option<i64>> {
    WEB_API_LIMITER.take().await;
    let schema = get_json(&web_api_url(
        "/IPlayerService/GetGameAchievements/v1/",
        &[
            ("appid", app_id.to_string()),
            ("language", "english".to_string()),
        ],
    )?)
    .await?;
    if !schema.is_object() || !truthy(schema.get("response")) {
        anyhow::bail!("Steam sent no achievement list for {app_id}");
    }
    let listed = live_defs(&schema).len() as i64;
    if listed > 0 {
        return Ok(Some(listed));
    }
    steam_store_achievement_total(app_id).await
}

/// A game's achievements with whichever credential the user has: the Web API key's full list, or the token's.
pub async fn steam_game_achievements(
    app_id: i64,
    credential: &SteamCredential,
) -> anyhow::Result<Option<AchievementsInfo>> {
    match credential {
        SteamCredential::Key(credential) => {
            let info = steam_achievements(app_id, &credential.key, &credential.steam_id64).await;
            Ok(info.map(|info| AchievementsInfo {
                provider: info.provider.or(Some(AchievementsProvider::Steam)),
                ..info
            }))
        }
        SteamCredential::Token(credential) => {
            steam_achievements_with_token(app_id, credential).await
        }
    }
}
