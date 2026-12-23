// The Steam store and Web API: the store page's metadata and CDN art (the 'steam' scraper), the current player count,
// achievements with the user's own key, and the storage requirement of a store page. Also the text helpers the other
// scrapers share (HTML to text, credentials masked in log lines).

use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::DateTime;
use indexmap::IndexMap;
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, ArtKind, Game, GameMetadata, GameMetadataLinks,
    MetadataCandidate, ScraperId, Settings, SourceId, SteamScreenshot,
};
use regex::{Captures, Regex};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::http::{http_bytes, http_json, HttpError, HttpOptions, RateLimiter, RequestInit};
use super::types::{ScrapedMedia, ScrapedResult, Scraper};
use crate::achievements::gog::js::{encode_uri_component, js_number, to_iso_string};
use crate::logger::{create_logger, Logger};
use crate::util::text::js_trim;

static LOG: LazyLock<Logger> = LazyLock::new(|| create_logger("scrapers:steam"));

const STORE_API: &str = "https://store.steampowered.com/api/appdetails";
pub const WEB_API: &str = "https://api.steampowered.com";
const CDN_BASE: &str = "https://cdn.cloudflare.steamstatic.com/steam/apps";
const STORE_PAGE: &str = "https://store.steampowered.com/app";
const APPDETAILS_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// The cache only has to spare a second store read for one game (the screenshot list, then the search and fetch of a
/// metadata refresh); 500 store pages held 10-20 MB of HTML until the app closed.
pub const APPDETAILS_CACHE_MAX: usize = 50;
const MAX_SCREENSHOTS: usize = 8;
const HEAD_TIMEOUT_MS: u64 = 10_000;

/// A limiter's rate: as given, or practically unlimited in the tests, which replaced `RateLimiter` with one that
/// never waits (rate limiting is covered by http_tests.rs).
pub(super) fn paced(per_second: f64) -> f64 {
    if cfg!(test) {
        1e9
    } else {
        per_second
    }
}

// The store API has an unofficial limit of roughly 200 calls per 5 minutes per IP; the Web API allows far more.
static STORE_LIMITER: LazyLock<RateLimiter> = LazyLock::new(|| RateLimiter::new(paced(1.0), 2.0));
/// Shared by every Steam Web API call (live data, achievements).
pub static WEB_API_LIMITER: LazyLock<RateLimiter> =
    LazyLock::new(|| RateLimiter::new(paced(4.0), 4.0));

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

// ---------------------------------------------------------------------------
// Steam response shapes (only the fields we read)
// ---------------------------------------------------------------------------

// PORT-NOTE: the TS cast Steam's JSON to these shapes unchecked. Here a field (or list entry) of another type than
// expected reads as absent, so one odd field never loses the whole page.

fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).ok())
}

fn lenient_or_default<'de, D: Deserializer<'de>, T: DeserializeOwned + Default>(
    d: D,
) -> Result<T, D::Error> {
    Ok(lenient(d)?.unwrap_or_default())
}

fn lenient_list<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> Result<Option<Vec<T>>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
        ),
        _ => None,
    })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamMetacritic {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub score: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamCategory {
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub id: i64,
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamGenre {
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub id: String,
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamAppScreenshot {
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub id: i64,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub path_thumbnail: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub path_full: Option<String>,
}

/// One video format's files.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamMovieFiles {
    #[serde(
        rename = "480",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub p480: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub max: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamMovie {
    #[serde(default, deserialize_with = "lenient_or_default")]
    pub id: i64,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub mp4: Option<SteamMovieFiles>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub webm: Option<SteamMovieFiles>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamAchievementsTotal {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub total: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamReleaseDate {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub coming_soon: Option<bool>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub date: Option<String>,
}

/// The system requirements' HTML lists.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamRequirementLists {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub minimum: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub recommended: Option<String>,
}

/// `pc_requirements`: HTML lists; an empty array when the app has none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SteamRequirements {
    // First: a struct would also be read from an array.
    None(Vec<Value>),
    Lists(SteamRequirementLists),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamAppDetails {
    #[serde(
        rename = "type",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub steam_appid: Option<i64>,
    /// A number or a string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_age: Option<Value>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub is_free: Option<bool>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub detailed_description: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub about_the_game: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub short_description: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub header_image: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub website: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub developers: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub publishers: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub metacritic: Option<SteamMetacritic>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub categories: Option<Vec<SteamCategory>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub genres: Option<Vec<SteamGenre>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub screenshots: Option<Vec<SteamAppScreenshot>>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub movies: Option<Vec<SteamMovie>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub achievements: Option<SteamAchievementsTotal>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_date: Option<SteamReleaseDate>,
    /// HTML lists; an empty array when the app has none.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub pc_requirements: Option<SteamRequirements>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub background: Option<String>,
    /// Set (`true`) on what load_steam_app_details hands out (trim_app_details): the HTML description and
    /// requirements are dropped, `description_text` and `storage_bytes` stand for them (absent: the page has none).
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub trimmed: Option<bool>,
    /// The description already as text (about_the_game, else detailed_description).
    #[serde(
        rename = "descriptionText",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub description_text: Option<String>,
    /// steam_storage_requirement's figure.
    #[serde(
        rename = "storageBytes",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub storage_bytes: Option<i64>,
}

// ---------------------------------------------------------------------------
// Shared text helpers (also used by the GOG scraper and the metadata service)
// ---------------------------------------------------------------------------

fn named_entity(name: &str) -> Option<&'static str> {
    Some(match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "ndash" => "–",
        "mdash" => "—",
        "hellip" => "…",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "laquo" => "«",
        "raquo" => "»",
        "eacute" => "é",
        "egrave" => "è",
        "agrave" => "à",
        "uuml" => "ü",
        "ouml" => "ö",
        "auml" => "ä",
        "szlig" => "ß",
        "ntilde" => "ñ",
        "ccedil" => "ç",
        _ => return None,
    })
}

static ENTITY: LazyLock<Regex> = LazyLock::new(|| re(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);"));

pub fn decode_html_entities(text: &str) -> String {
    ENTITY
        .replace_all(text, |caps: &Captures<'_>| {
            let entity = &caps[1];
            if let Some(number) = entity.strip_prefix('#') {
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => number.parse::<u32>(),
                };
                return match code {
                    // A lone surrogate, which a Rust string cannot hold, becomes the replacement character.
                    Ok(code) if code > 0 && code <= 0x10ffff => {
                        char::from_u32(code).unwrap_or('\u{FFFD}').to_string()
                    }
                    _ => caps[0].to_string(),
                };
            }
            named_entity(&entity.to_ascii_lowercase())
                .unwrap_or(&caps[0])
                .to_string()
        })
        .into_owned()
}

static HTML_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        // The TS back-reference (`</\1>`), written out for both elements.
        (
            re(
                r"(?i)<\s*script[^>]*>[\s\S]*?</\s*script\s*>|<\s*style[^>]*>[\s\S]*?</\s*style\s*>",
            ),
            "",
        ),
        (re(r"(?i)<\s*br\s*/?\s*>"), "\n"),
        (re(r"(?i)<\s*li[^>]*>"), "\n• "),
        (
            re(r"(?i)</\s*(p|div|h[1-6]|ul|ol|tr|blockquote|section|article|table)\s*>"),
            "\n\n",
        ),
        (
            re(r"(?i)<\s*(p|h[1-6]|ul|ol|tr|blockquote|section|article|table)[^>]*>"),
            "\n",
        ),
        (re(r"<[^>]+>"), ""),
    ]
});
static SPACE_RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (re(r"\r"), ""),
        (re(r"[ \t\x0B\x0C\x{A0}]+"), " "),
        (re(r" *\n *"), "\n"),
        (re(r"\n{3,}"), "\n\n"),
    ]
});

fn apply_rules(text: &str, rules: &[(Regex, &'static str)]) -> String {
    rules.iter().fold(text.to_string(), |text, (from, to)| {
        from.replace_all(&text, *to).into_owned()
    })
}

/// Turn store-page HTML into readable plain text: paragraphs become blank lines, lists become bullets.
pub fn html_to_text(html: Option<&str>) -> Option<String> {
    let html = html.filter(|h| !h.is_empty())?;
    let text = decode_html_entities(&apply_rules(html, &HTML_RULES));
    let text = apply_rules(&text, &SPACE_RULES);
    let text = js_trim(&text);
    (!text.is_empty()).then(|| text.to_string())
}

// The TS look-behind (no word character before the name) as a captured character: a value never reaches past the
// delimiter before the next name, so no match is lost.
static SECRET_PAIR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(^|[^A-Za-z0-9_])((?i:y|key|apikey|api_key|devpassword|sspassword|ssid|devid|client_secret|client_id|access_token|token|steamid)=)[^&\s\x{FEFF}"']+"#,
    )
});
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?-u:\b)Bearer[\s\x{FEFF}]+[A-Za-z0-9._~+/=-]+"));

/// Strip API keys, passwords and tokens from URLs and error messages before they reach a log line.
pub fn redact_secrets(text: &str) -> String {
    let masked = SECRET_PAIR.replace_all(text, "${1}${2}***");
    BEARER.replace_all(&masked, "Bearer ***").into_owned()
}

/// A loggable one-line description of an error; never includes credentials.
pub fn describe_error(err: &anyhow::Error) -> String {
    match err.downcast_ref::<HttpError>() {
        Some(http) => redact_secrets(&format!("HTTP {} {}", http.status, http.url)),
        None => redact_secrets(&err.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Game -> Steam app id
// ---------------------------------------------------------------------------

/// `Number.parseInt(text, 10)`, when it is a whole number above 0.
pub(super) fn parse_positive_id(text: &str) -> Option<i64> {
    let text = js_trim(text);
    let text = text.strip_prefix('+').unwrap_or(text);
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    text[..end].parse::<i64>().ok().filter(|n| *n > 0)
}

/// The Steam app id of a game: `extra.steamAppId`, or the external id of a game from the Steam provider.
pub fn steam_app_id_of(game: &Game) -> Option<i64> {
    // `extra?.steamAppId ?? (...)`: null counts as absent.
    let extra = game
        .extra
        .as_ref()
        .and_then(|extra| extra.get("steamAppId"))
        .filter(|value| !value.is_null());
    match extra {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|n| n.fract() == 0.0 && *n > 0.0)
            .map(|n| n as i64),
        Some(Value::String(text)) => parse_positive_id(text),
        Some(_) => None,
        None if game.source == SourceId::Steam => parse_positive_id(&game.external_id),
        None => None,
    }
}

// ---------------------------------------------------------------------------
// Mapping
// ---------------------------------------------------------------------------

/// The month of an English name or abbreviation, by its first four letters, else its first three.
fn month_number(name: &str) -> Option<&'static str> {
    let of = |key: &str| {
        Some(match key {
            "jan" => "01",
            "feb" => "02",
            "mar" => "03",
            "apr" => "04",
            "may" => "05",
            "jun" => "06",
            "jul" => "07",
            "aug" => "08",
            "sep" | "sept" => "09",
            "oct" => "10",
            "nov" => "11",
            "dec" => "12",
            _ => return None,
        })
    };
    let lower = name.to_ascii_lowercase();
    of(lower.get(..4).unwrap_or(&lower)).or_else(|| of(lower.get(..3).unwrap_or(&lower)))
}

static MONTH_DAY_YEAR: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([A-Za-z]+)[\s\x{FEFF}]+([0-9]{1,2}),?[\s\x{FEFF}]+([0-9]{4})$"));
static DAY_MONTH_YEAR: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([0-9]{1,2})[\s\x{FEFF}]+([A-Za-z]+),?[\s\x{FEFF}]+([0-9]{4})$"));
static MONTH_YEAR: LazyLock<Regex> =
    LazyLock::new(|| re(r"^([A-Za-z]+),?[\s\x{FEFF}]+([0-9]{4})$"));
static ISO_DATE: LazyLock<Regex> = LazyLock::new(|| re(r"^([0-9]{4})-([0-9]{2})(?:-([0-9]{2}))?$"));
static ANY_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"(?-u:\b)((?:19|20)[0-9]{2})(?-u:\b)"));

/// Parse Steam's locale-formatted release strings ("Apr 18, 2011", "18 Apr, 2011", "April 2011", "2011", "Q4 2026")
/// into 'YYYY-MM-DD', 'YYYY-MM' or 'YYYY'. Returns `None` for "Coming soon" / "To be announced".
pub fn parse_steam_release_date(text: Option<&str>) -> Option<String> {
    let s = js_trim(text?).replace('.', "");
    if let Some(m) = MONTH_DAY_YEAR.captures(&s) {
        if let Some(month) = month_number(&m[1]) {
            return Some(format!("{}-{month}-{:0>2}", &m[3], &m[2]));
        }
    }
    if let Some(m) = DAY_MONTH_YEAR.captures(&s) {
        if let Some(month) = month_number(&m[2]) {
            return Some(format!("{}-{month}-{:0>2}", &m[3], &m[1]));
        }
    }
    if let Some(m) = MONTH_YEAR.captures(&s) {
        if let Some(month) = month_number(&m[1]) {
            return Some(format!("{}-{month}", &m[2]));
        }
    }
    if ISO_DATE.is_match(&s) {
        return Some(s);
    }
    ANY_YEAR.captures(&s).map(|m| m[1].to_string())
}

pub fn steam_cdn_url(app_id: i64, file: &str) -> String {
    format!("{CDN_BASE}/{app_id}/{file}")
}

/// `text?.trim() || undefined`.
fn trimmed_text(text: Option<&str>) -> Option<String> {
    text.map(js_trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

fn unique<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let t = js_trim(value);
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Every screenshot of a store page, in the store's order: thumbnail and full size (the full one stands in for a
/// missing thumbnail and the other way round; one with neither is skipped).
pub fn steam_screenshots_of(data: &SteamAppDetails) -> Vec<SteamScreenshot> {
    data.screenshots
        .iter()
        .flatten()
        .filter_map(|s| {
            let full = trimmed_text(s.path_full.as_deref());
            let thumbnail = trimmed_text(s.path_thumbnail.as_deref()).or_else(|| full.clone())?;
            Some(SteamScreenshot {
                full: full.unwrap_or_else(|| thumbnail.clone()),
                thumbnail,
                ..SteamScreenshot::default()
            })
        })
        .collect()
}

fn description_of(data: &SteamAppDetails) -> Option<String> {
    html_to_text(data.about_the_game.as_deref())
        .or_else(|| html_to_text(data.detailed_description.as_deref()))
}

/// Pure mapping of an appdetails `data` block to PlayOut metadata and the canonical CDN art URLs.
pub fn map_steam_app_details(app_id: i64, data: &SteamAppDetails) -> ScrapedResult {
    let description = if data.trimmed == Some(true) {
        data.description_text.clone()
    } else {
        description_of(data)
    };
    let screenshots: Vec<String> = data
        .screenshots
        .iter()
        .flatten()
        .filter_map(|s| s.path_full.clone())
        .filter(|u| !u.is_empty())
        .take(MAX_SCREENSHOTS)
        .collect();
    let movie = data.movies.as_ref().and_then(|movies| movies.first());
    let mp4 = movie.and_then(|m| m.mp4.as_ref());
    let webm = movie.and_then(|m| m.webm.as_ref());
    let video = mp4
        .and_then(|f| f.max.clone())
        .or_else(|| webm.and_then(|f| f.max.clone()))
        .or_else(|| mp4.and_then(|f| f.p480.clone()))
        .or_else(|| webm.and_then(|f| f.p480.clone()));
    let strings = |list: &Option<Vec<String>>| unique(list.iter().flatten().map(String::as_str));

    ScrapedResult {
        title: trimmed_text(data.name.as_deref()),
        metadata: GameMetadata {
            description,
            short_description: html_to_text(data.short_description.as_deref()),
            release_date: parse_steam_release_date(
                data.release_date.as_ref().and_then(|r| r.date.as_deref()),
            ),
            developers: Some(strings(&data.developers)),
            publishers: Some(strings(&data.publishers)),
            genres: Some(unique(
                data.genres.iter().flatten().map(|g| g.description.as_str()),
            )),
            tags: Some(unique(
                data.categories
                    .iter()
                    .flatten()
                    .map(|c| c.description.as_str()),
            )),
            rating: data
                .metacritic
                .as_ref()
                .and_then(|m| m.score)
                .filter(|score| (0.0..=100.0).contains(score)),
            links: Some(GameMetadataLinks {
                store: Some(format!("{STORE_PAGE}/{app_id}")),
                website: trimmed_text(data.website.as_deref()),
            }),
            sources: Some(IndexMap::from([("steam".to_string(), app_id.to_string())])),
            ..GameMetadata::default()
        },
        media: ScrapedMedia {
            cover: Some(steam_cdn_url(app_id, "library_600x900_2x.jpg")),
            hero: Some(steam_cdn_url(app_id, "library_hero.jpg")),
            logo: Some(steam_cdn_url(app_id, "logo.png")),
            screenshots: Some(screenshots),
            video,
            ..ScrapedMedia::default()
        },
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn non_empty(text: &Option<String>) -> Option<String> {
    text.clone().filter(|t| !t.is_empty())
}

/// Only what PlayOut reads of a store page (map_steam_app_details, the screenshot list, the storage figure, the
/// release date): a page is 15-30 KB, mostly description and requirements HTML, and this keeps 3-6 KB. The
/// description is kept as text, never dropped, so a metadata fetch after the screenshot read of the same game still
/// gets it. A trimmed page is returned as it is.
pub fn trim_app_details(data: &SteamAppDetails) -> SteamAppDetails {
    if data.trimmed == Some(true) {
        return data.clone();
    }
    let sizes = |files: &Option<SteamMovieFiles>| {
        Some(SteamMovieFiles {
            p480: files.as_ref().and_then(|f| non_empty(&f.p480)),
            max: files.as_ref().and_then(|f| non_empty(&f.max)),
        })
    };
    SteamAppDetails {
        trimmed: Some(true),
        type_: data.type_.clone(),
        name: data.name.clone(),
        steam_appid: data.steam_appid,
        description_text: description_of(data),
        short_description: non_empty(&data.short_description),
        website: non_empty(&data.website),
        developers: data.developers.clone(),
        publishers: data.publishers.clone(),
        metacritic: data
            .metacritic
            .as_ref()
            .and_then(|m| m.score)
            .map(|score| SteamMetacritic {
                score: Some(score),
                url: None,
            }),
        categories: data.categories.clone(),
        genres: data.genres.clone(),
        screenshots: data.screenshots.as_ref().map(|list| {
            list.iter()
                .map(|s| SteamAppScreenshot {
                    id: s.id,
                    path_thumbnail: non_empty(&s.path_thumbnail),
                    path_full: non_empty(&s.path_full),
                })
                .collect()
        }),
        movies: data
            .movies
            .as_ref()
            .and_then(|movies| movies.first())
            .map(|movie| {
                vec![SteamMovie {
                    id: movie.id,
                    name: None,
                    mp4: sizes(&movie.mp4),
                    webm: sizes(&movie.webm),
                }]
            }),
        release_date: data.release_date.clone(),
        storage_bytes: steam_storage_requirement(data),
        ..SteamAppDetails::default()
    }
}

#[derive(Clone)]
struct CachedPage {
    at: i64,
    data: Option<SteamAppDetails>,
}

type PageCache = IndexMap<i64, CachedPage>;

#[cfg(not(test))]
fn with_cache<R>(f: impl FnOnce(&mut PageCache) -> R) -> R {
    static CACHE: LazyLock<parking_lot::Mutex<PageCache>> = LazyLock::new(Default::default);
    f(&mut CACHE.lock())
}

/// In tests, a cache per thread, like the stubbed transport (`set_fetch_for_tests`): the TS tests had a module of
/// their own per file, and parallel tests must not see each other's pages.
#[cfg(test)]
fn with_cache<R>(f: impl FnOnce(&mut PageCache) -> R) -> R {
    thread_local! {
        static CACHE: std::cell::RefCell<PageCache> = std::cell::RefCell::new(PageCache::new());
    }
    CACHE.with(|cache| f(&mut cache.borrow_mut()))
}

#[cfg(test)]
thread_local! {
    static NOW_FOR_TESTS: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

/// `vi.setSystemTime(ms)` for the page cache of the calling thread; `None`: the real clock again.
#[cfg(test)]
pub(crate) fn set_steam_now_for_tests(ms: Option<i64>) {
    NOW_FOR_TESTS.with(|now| now.set(ms));
}

fn now_ms() -> i64 {
    #[cfg(test)]
    if let Some(ms) = NOW_FOR_TESTS.with(|now| now.get()) {
        return ms;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Kept in the order read: expired entries are swept from the front on every insert, then the oldest past the cap.
fn remember(app_id: i64, data: Option<SteamAppDetails>) {
    let at = now_ms();
    with_cache(|cache| {
        cache.shift_remove(&app_id);
        let expired = cache
            .values()
            .take_while(|entry| at - entry.at >= APPDETAILS_TTL_MS)
            .count();
        let over = (cache.len() + 1).saturating_sub(APPDETAILS_CACHE_MAX);
        cache.drain(..expired.max(over));
        cache.insert(app_id, CachedPage { at, data });
    });
}

/// Test hook: how many store pages are cached.
pub fn steam_cache_size() -> usize {
    with_cache(|cache| cache.len())
}

/// appdetails for one app, trimmed (trim_app_details); `None` when Steam has no store page for it. Cached for 24 h
/// (Steam serves max-age=3600).
pub async fn load_steam_app_details(app_id: i64) -> anyhow::Result<Option<SteamAppDetails>> {
    let cached = with_cache(|cache| {
        cache
            .get(&app_id)
            .filter(|entry| now_ms() - entry.at < APPDETAILS_TTL_MS)
            .cloned()
    });
    if let Some(cached) = cached {
        return Ok(cached.data);
    }
    STORE_LIMITER.take().await;
    let envelope: Value = http_json(
        &format!("{STORE_API}?appids={app_id}&cc=us&l=english"),
        None,
        HttpOptions {
            timeout_ms: Some(20_000),
            retries: Some(2),
            ..HttpOptions::default()
        },
    )
    .await?;
    let entry = envelope
        .get(app_id.to_string())
        .filter(|entry| entry.get("success").and_then(Value::as_bool) == Some(true));
    let data = match entry.and_then(|entry| entry.get("data")) {
        Some(data @ Value::Object(_)) => {
            Some(serde_json::from_value::<SteamAppDetails>(data.clone())?)
        }
        // An empty list instead of a block: a page that says nothing.
        Some(Value::Array(_)) => Some(SteamAppDetails::default()),
        _ => None,
    }
    .map(|data| trim_app_details(&data));
    remember(app_id, data.clone());
    Ok(data)
}

/// How many achievements the Steam store page of the app lists (appdetails `filters=achievements`, no credential).
/// Steam answers `"data":[]` for an app without achievements (Call of Duty: United Offensive, 2640: 0) and
/// `"success":false` for an app it has no store page for (`None`: the store cannot say). Fails when the store cannot
/// be asked (offline, a rate limit, an error status).
pub async fn steam_store_achievement_total(app_id: i64) -> anyhow::Result<Option<i64>> {
    STORE_LIMITER.take().await;
    let envelope: Value = http_json(
        &format!("{STORE_API}?appids={app_id}&filters=achievements"),
        None,
        HttpOptions {
            timeout_ms: Some(20_000),
            retries: Some(1),
            ..HttpOptions::default()
        },
    )
    .await?;
    let Some(entry) = envelope
        .get(app_id.to_string())
        .filter(|entry| entry.get("success") == Some(&Value::Bool(true)))
    else {
        return Ok(None);
    };
    let total = entry
        .get("data")
        .and_then(|data| data.get("achievements"))
        .and_then(|achievements| achievements.get("total"))
        .map_or(0.0, js_number);
    Ok(Some(if total.is_finite() && total > 0.0 {
        total.floor() as i64
    } else {
        0
    }))
}

/// HEAD each URL in turn and return the first one the CDN serves; `None` when none exists.
///
/// PORT-NOTE: goes through scrapers/http (one attempt) instead of a bare `fetch`, for its transport and test seam;
/// a HEAD answer has no body, so nothing more is downloaded.
pub async fn first_available_url(urls: &[String]) -> Option<String> {
    for url in urls {
        let answer = http_bytes(
            url,
            RequestInit {
                method: Some("HEAD".to_string()),
                ..RequestInit::default()
            },
            HttpOptions {
                timeout_ms: Some(HEAD_TIMEOUT_MS),
                retries: Some(0),
                ..HttpOptions::default()
            },
        )
        .await;
        let Err(err) = answer else {
            return Some(url.clone());
        };
        match err.downcast_ref::<HttpError>().map(|http| http.status) {
            Some(status) if status != 0 => LOG.debug(format!("cdn {status} {url}")),
            _ => {
                // Network trouble: let the downloader decide instead of dropping the art.
                LOG.debug(format!("cdn check failed {url}: {}", describe_error(&err)));
                return Some(url.clone());
            }
        }
    }
    None
}

async fn candidate_for(app_id: i64) -> anyhow::Result<Option<MetadataCandidate>> {
    Ok(load_steam_app_details(app_id)
        .await?
        .map(|data| MetadataCandidate {
            scraper: ScraperId::Steam,
            external_id: app_id.to_string(),
            title: trimmed_text(data.name.as_deref())
                .unwrap_or_else(|| format!("Steam app {app_id}")),
            by_id: None,
            alt_titles: None,
            release_date: parse_steam_release_date(
                data.release_date.as_ref().and_then(|r| r.date.as_deref()),
            ),
            platform: Some("PC".to_string()),
            platform_ids: None,
            cover: Some(steam_cdn_url(app_id, "library_600x900.jpg")),
        }))
}

/// Steam store scraper: metadata from the keyless `appdetails` endpoint and art straight from the CDN.
/// Only games with a Steam app id are handled; a free-text query cannot be searched without a key.
#[derive(Debug, Clone, Copy, Default)]
pub struct SteamStoreScraper;

/// The one Steam store scraper (`steamStoreScraper`).
pub static STEAM_STORE_SCRAPER: LazyLock<Arc<SteamStoreScraper>> =
    LazyLock::new(|| Arc::new(SteamStoreScraper));

// PORT-NOTE: the logic lives in these inherent methods and the trait forwards to them, as in gog_api.rs.
impl SteamStoreScraper {
    pub const ID: ScraperId = ScraperId::Steam;
    pub const ID_ONLY: bool = true;

    pub fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    pub async fn search(
        &self,
        game: &Game,
        _settings: &Settings,
        _query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let Some(app_id) = steam_app_id_of(game) else {
            return Ok(Vec::new());
        };
        Ok(candidate_for(app_id)
            .await?
            .map(|candidate| MetadataCandidate {
                by_id: Some(true),
                ..candidate
            })
            .into_iter()
            .collect())
    }

    pub async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        _settings: &Settings,
        _kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let Some(app_id) = parse_positive_id(&candidate.external_id) else {
            anyhow::bail!("Invalid Steam app id \"{}\"", candidate.external_id);
        };
        let Some(data) = load_steam_app_details(app_id).await? else {
            anyhow::bail!("Steam has no store page for app {app_id} ({})", game.title);
        };
        let mut result = map_steam_app_details(app_id, &data);
        // library_600x900.jpg is only 300x450; older apps lack the _2x variant, a hero or a logo altogether.
        let cdn = |file: &str| steam_cdn_url(app_id, file);
        let covers = [cdn("library_600x900_2x.jpg"), cdn("library_600x900.jpg")];
        let heroes = [cdn("library_hero.jpg"), cdn("header.jpg")];
        let logos = [cdn("logo.png")];
        let (cover, hero, logo) = tokio::join!(
            first_available_url(&covers),
            first_available_url(&heroes),
            first_available_url(&logos)
        );
        result.media.cover = cover;
        result.media.hero = hero;
        result.media.logo = logo;
        Ok(result)
    }
}

#[async_trait]
impl Scraper for SteamStoreScraper {
    fn id(&self) -> ScraperId {
        SteamStoreScraper::ID
    }

    fn id_only(&self) -> bool {
        SteamStoreScraper::ID_ONLY
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        SteamStoreScraper::is_configured(self, settings)
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        SteamStoreScraper::search(self, game, settings, query).await
    }

    async fn fetch(
        &self,
        game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        SteamStoreScraper::fetch(self, game, candidate, settings, kinds).await
    }
}

// ---------------------------------------------------------------------------
// Live data (Steam Web API)
// ---------------------------------------------------------------------------

fn query(params: &[(&str, &str)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", encode_uri_component(k), encode_uri_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn live_options(timeout_ms: u64) -> HttpOptions {
    HttpOptions {
        timeout_ms: Some(timeout_ms),
        retries: Some(1),
        ..HttpOptions::default()
    }
}

/// Players currently in the app (keyless). `None` when Steam does not know the app or the call fails.
pub async fn steam_current_players(app_id: i64) -> Option<i64> {
    if app_id <= 0 {
        return None;
    }
    WEB_API_LIMITER.take().await;
    let url = format!(
        "{WEB_API}/ISteamUserStats/GetNumberOfCurrentPlayers/v1/?{}",
        query(&[("appid", &app_id.to_string())])
    );
    let body = match http_json::<Value>(&url, None, live_options(10_000)).await {
        Ok(body) => body,
        Err(err) => {
            LOG.debug(format!(
                "current players unavailable for {app_id}: {}",
                describe_error(&err)
            ));
            return None;
        }
    };
    let response = body.get("response")?;
    if response
        .get("result")
        .is_some_and(|result| result.as_f64() != Some(1.0))
    {
        return None;
    }
    response
        .get("player_count")
        .and_then(Value::as_f64)
        .map(|count| count as i64)
}

/// The game's achievement list with the player's progress: GetSchemaForGame (definitions, icons) merged with
/// GetPlayerAchievements (unlocked flags, unlock times). Requires the user's Web API key and SteamID64; `None` when
/// either is missing, the game has no achievements, or the profile's game details are private.
pub async fn steam_achievements(
    app_id: i64,
    api_key: &str,
    steam_id64: &str,
) -> Option<AchievementsInfo> {
    let key = js_trim(api_key);
    let steamid = js_trim(steam_id64);
    if key.is_empty() || steamid.is_empty() || app_id <= 0 {
        return None;
    }
    let appid = app_id.to_string();
    WEB_API_LIMITER.take().await;
    let schema_url = format!(
        "{WEB_API}/ISteamUserStats/GetSchemaForGame/v2/?{}",
        query(&[("key", key), ("appid", &appid), ("l", "english")])
    );
    let schema = match http_json::<Value>(&schema_url, None, live_options(15_000)).await {
        Ok(schema) => schema,
        Err(err) => {
            LOG.warn(format!(
                "achievements failed for {app_id}: {}",
                describe_error(&err)
            ));
            return None;
        }
    };
    let defs = schema
        .pointer("/game/availableGameStats/achievements")
        .and_then(Value::as_array)
        .filter(|defs| !defs.is_empty())?;

    WEB_API_LIMITER.take().await;
    let player_url = format!(
        "{WEB_API}/ISteamUserStats/GetPlayerAchievements/v1/?{}",
        query(&[
            ("key", key),
            ("steamid", steamid),
            ("appid", &appid),
            ("l", "english")
        ])
    );
    let player = match http_json::<Value>(&player_url, None, live_options(15_000)).await {
        Ok(player) => player,
        Err(err) => {
            // 403 = profile not public, 400 = app has no stats for this user.
            LOG.debug(format!(
                "player achievements unavailable for {app_id}: {}",
                describe_error(&err)
            ));
            return None;
        }
    };
    let stats = player.get("playerstats").filter(|stats| !stats.is_null());
    let Some(stats) = stats.filter(|stats| stats.get("success") != Some(&Value::Bool(false)))
    else {
        LOG.debug(format!(
            "player achievements unavailable for {app_id}: {}",
            stats
                .and_then(|stats| stats.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("no playerstats")
        ));
        return None;
    };
    let unlocked_by_name: IndexMap<&str, Option<f64>> = stats
        .get("achievements")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|a| a.get("achieved").and_then(Value::as_f64) == Some(1.0))
        .filter_map(|a| {
            Some((
                a.get("apiname")?.as_str()?,
                a.get("unlocktime").and_then(Value::as_f64),
            ))
        })
        .collect();

    let list: Vec<AchievementsInfoListItem> = defs
        .iter()
        .map(|d| {
            let text = |field: &str| d.get(field).and_then(Value::as_str);
            let id = text("name").unwrap_or_default();
            let unlock = unlocked_by_name.get(id);
            let unlocked = unlock.is_some();
            let icon = text("icon");
            AchievementsInfoListItem {
                id: id.to_string(),
                name: trimmed_text(text("displayName")).unwrap_or_else(|| id.to_string()),
                description: trimmed_text(text("description")),
                unlocked,
                unlocked_at: unlock
                    .copied()
                    .flatten()
                    .filter(|time| *time != 0.0)
                    .and_then(|time| DateTime::from_timestamp_millis((time * 1000.0) as i64))
                    .map(|date| to_iso_string(&date)),
                icon: if unlocked {
                    icon
                } else {
                    text("icongray").or(icon)
                }
                .map(str::to_string),
                hidden: Some(d.get("hidden").and_then(Value::as_f64) == Some(1.0)),
                ..AchievementsInfoListItem::default()
            }
        })
        .collect();
    Some(AchievementsInfo {
        total: list.len() as i64,
        unlocked: list.iter().filter(|a| a.unlocked).count() as i64,
        list,
        ..AchievementsInfo::default()
    })
}

// ---------------------------------------------------------------------------
// Storage requirement
// ---------------------------------------------------------------------------

static STORAGE_LABEL: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:storage|hard\s*(?:disk|drive)(?:\s*space)?|disk\s*space|hdd|free\s*space)\s*:")
});
static LINE_BREAK: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)<br\s*/?>|</li>"));
static ANY_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"<[^>]+>"));
static GIB: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)gib(?-u:\b)"));
static MIB: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)mib(?-u:\b)"));
static AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)([0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?|[0-9]+(?:[.,][0-9]+)?)[\s\x{FEFF}]*(kb|mb|gb|tb)(?-u:\b)",
    )
});
static GROUPED: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]{1,3}(?:,[0-9]{3})+(?:\.[0-9]+)?$"));

fn unit_bytes(unit: &str) -> f64 {
    match unit.to_ascii_lowercase().as_str() {
        "mb" => 1024f64.powi(2),
        "gb" => 1024f64.powi(3),
        "tb" => 1024f64.powi(4),
        _ => 1024.0,
    }
}

/// The disk space a requirements list asks for, in bytes ("Storage: 8 GB available space", "Hard Drive: 500 MB",
/// "Hard Disk Space: 1,5 GB"); `None` when it names none. Units are read the way stores mean them (1 GB = 1024 MB),
/// so the figure shows as written.
pub fn parse_storage_requirement(html: Option<&str>) -> Option<i64> {
    let html = html.filter(|h| !h.is_empty())?;
    let text = LINE_BREAK.replace_all(html, "\n");
    let text = ANY_TAG.replace_all(&text, " ").replace("&nbsp;", " ");
    for line in text.split('\n') {
        let Some(label) = STORAGE_LABEL.find(line) else {
            continue;
        };
        let rest = GIB.replace_all(&line[label.end()..], "GB");
        let rest = MIB.replace_all(&rest, "MB");
        let Some(m) = AMOUNT.captures(&rest) else {
            continue;
        };
        // "1,200 MB" groups thousands; "1,5 GB" is a decimal comma.
        let digits = if GROUPED.is_match(&m[1]) {
            m[1].replace(',', "")
        } else {
            m[1].replace(',', ".")
        };
        let bytes = (digits.parse::<f64>().unwrap_or(0.0) * unit_bytes(&m[2]) + 0.5).floor();
        if bytes > 0.0 {
            return Some(bytes as i64);
        }
    }
    None
}

/// Steam's storage requirement for an app: the recommended list's, else the minimum's.
pub fn steam_storage_requirement(data: &SteamAppDetails) -> Option<i64> {
    if data.trimmed == Some(true) {
        return data.storage_bytes;
    }
    match &data.pc_requirements {
        Some(SteamRequirements::Lists(req)) => {
            parse_storage_requirement(req.recommended.as_deref())
                .or_else(|| parse_storage_requirement(req.minimum.as_deref()))
        }
        _ => None,
    }
}

/// Forget cached appdetails (tests; the main window parked: window_park.rs).
pub fn clear_steam_caches() {
    with_cache(|cache| cache.clear());
}
