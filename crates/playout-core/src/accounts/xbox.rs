// Xbox / Microsoft Store account: Playnite's Azure app code flow, XBL + XSTS tokens, and the titlehub title history
// (titles played at least once; never-played purchases need the Collections API, a later release). See
// docs/research/store-accounts.md §4.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use futures::future::BoxFuture;
use indexmap::IndexMap;
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use playout_shared::js_date::date_parse_ms;
use playout_shared::types::{ClientInfo, Game, OwnedGame, StoreSourceId};

use super::api::{api_json, form_body, refresh_failure, request_init, ApiCallOptions};
use super::types::{
    describe_error, AccountContext, AccountTokens, AuthPage, AuthPageContext, AuthWindow,
    InstallSpec, SessionExpiredError, StoreAccount,
};
use crate::i18n::t_main;
use crate::scrapers::http::RequestInit;
use crate::util::text::{js_trim, remove_trademarks};

const CLIENT_ID: &str = "38cd2fa8-66fd-4760-afb2-405eb65d5b0c";
const REDIRECT_URI: &str = "https://login.live.com/oauth20_desktop.srf";
const SCOPE: &str = "Xboxlive.signin Xboxlive.offline_access";
/// `client_id`, the scope (`encodeURIComponent` with `%20` as `+`) and the redirect URI (`encodeURIComponent`) are
/// the constants above, written out because a Rust `const` cannot be computed from them.
pub const XBOX_LOGIN_URL: &str = "https://login.live.com/oauth20_authorize.srf?client_id=38cd2fa8-66fd-4760-afb2-405eb65d5b0c&response_type=code&approval_prompt=auto&scope=Xboxlive.signin+Xboxlive.offline_access&redirect_uri=https%3A%2F%2Flogin.live.com%2Foauth20_desktop.srf";
const TOKEN_URL: &str = "https://login.live.com/oauth20_token.srf";
const XBL_URL: &str = "https://user.auth.xboxlive.com/user/authenticate";
const XSTS_URL: &str = "https://xsts.auth.xboxlive.com/xsts/authorize";
const TITLEHUB_URL: &str = "https://titlehub.xboxlive.com";
const USERSTATS_URL: &str = "https://userstats.xboxlive.com/batch";
const EXPIRY_MARGIN_MS: i64 = 60_000;
const STATS_BATCH: usize = 100;

// ---------------------------------------------------------------------------
// Seams to the modules written alongside this one (accounts/api, accounts/types, scrapers/http). Every call into
// them goes through one of these small functions, so a differing signature is fixed in one place.
// ---------------------------------------------------------------------------

/// `{ method: 'POST', headers, body }`.
fn post_init(headers: &[(&str, &str)], body: String) -> RequestInit {
    request_init(Some("POST"), headers, Some(body))
}

/// `{ headers }`.
fn get_init(headers: &[(&str, &str)]) -> RequestInit {
    request_init(None, headers, None)
}

/// `{ store: 'Xbox' }`.
fn store_options() -> ApiCallOptions {
    ApiCallOptions::store("Xbox")
}

/// `{ store: 'Xbox', authStatuses: [400, 401, 403] }`.
fn token_options() -> ApiCallOptions {
    ApiCallOptions::with_auth_statuses("Xbox", &[400, 401, 403])
}

/// `{ store: 'Xbox', ...OPTIONAL_CALL_RETRY }`.
fn optional_call_options() -> ApiCallOptions {
    ApiCallOptions::store("Xbox").optional_call()
}

fn form(fields: &[(&str, &str)]) -> String {
    let fields: Vec<(&str, Option<&str>)> = fields
        .iter()
        .map(|(key, value)| (*key, Some(*value)))
        .collect();
    form_body(&fields)
}

/// Open the sign-in page and wait for the redirect that carries the authorization code.
async fn capture_code(win: &dyn AuthWindow) -> anyhow::Result<Option<String>> {
    let code = win
        .run(AuthPage::<String> {
            url: XBOX_LOGIN_URL.to_string(),
            allowed_sites: Some(XBOX_SITES.iter().map(|site| site.to_string()).collect()),
            on_navigate: Some(Arc::new(
                |ctx: AuthPageContext| -> BoxFuture<'static, anyhow::Result<Option<String>>> {
                    let code = code_from_redirect(&ctx.url);
                    Box::pin(async move { Ok(code) })
                },
            )),
            ..AuthPage::default()
        })
        .await?;
    // `if (!code) return null`.
    Ok(code.filter(|code| !code.is_empty()))
}

// ---------------------------------------------------------------------------
// JavaScript semantics the importer depends on
// ---------------------------------------------------------------------------

/// JS `\s` (the `regex` crate's `\s` has U+0085 and lacks U+FEFF).
const WS: &str = r"[\t\n\x0B\x0C\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";

fn static_regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static regex")
}

static PC_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(&format!(
        r"{WS}*\((?i-u:PC|Windows|Windows 10|Windows 11)\){WS}*"
    ))
});
static FOR_WINDOWS: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(&format!(
        r"{WS}*(?:-|–)?{WS}*(?i-u:for Windows(?: 10| 11)?){WS}*$"
    ))
});
static DASH_WINDOWS: LazyLock<Regex> = LazyLock::new(|| {
    static_regex(&format!(
        r"{WS}*(?:-|–){WS}*(?i-u:Windows(?: 10| 11)?){WS}*$"
    ))
});
static SPACES: LazyLock<Regex> = LazyLock::new(|| static_regex(&format!("{WS}+")));
static RELEASE_DATE: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r"^([0-9]{4}-[0-9]{2}-[0-9]{2})"));
static DECIMAL_LITERAL: LazyLock<Regex> =
    LazyLock::new(|| static_regex(r"^[+-]?(?:[0-9]+\.?[0-9]*|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$"));

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// `new Date(ms).toISOString()`; an error where JS throws "Invalid time value".
fn iso_from_ms(ms: f64) -> anyhow::Result<String> {
    if !ms.is_finite() {
        anyhow::bail!("Invalid time value");
    }
    DateTime::<Utc>::from_timestamp_millis(ms.trunc() as i64)
        .map(|at| at.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| anyhow::anyhow!("Invalid time value"))
}

/// `Date.parse(iso) - Date.now() > EXPIRY_MARGIN_MS` (false for an unreadable date, as a NaN comparison is).
fn still_valid(iso: &str) -> bool {
    date_parse_ms(iso).is_some_and(|at| at - now_ms() > EXPIRY_MARGIN_MS)
}

/// JS `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// JS `Number(text)`: white space around it ignored, '' is 0, decimal, hex, octal and binary literals and
/// "Infinity"; anything else is NaN.
fn js_number(text: &str) -> f64 {
    let t = js_trim(text);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefixes, radix) in [
        (["0x", "0X"], 16u32),
        (["0o", "0O"], 8u32),
        (["0b", "0B"], 2u32),
    ] {
        for prefix in prefixes {
            if let Some(digits) = t.strip_prefix(prefix) {
                if digits.is_empty() {
                    return f64::NAN;
                }
                let mut n = 0f64;
                for c in digits.chars() {
                    match c.to_digit(radix) {
                        Some(d) => n = n * f64::from(radix) + f64::from(d),
                        None => return f64::NAN,
                    }
                }
                return n;
            }
        }
    }
    if !DECIMAL_LITERAL.is_match(t) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// JS `String(value)` for a JSON value.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{f:.0}"),
            (_, _, Some(f)) => f.to_string(),
            _ => n.to_string(),
        },
        Value::String(s) => s.clone(),
        // Array.prototype.toString: the elements joined by ',', null as ''.
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS `Number(value)` for a JSON value; `None` is `undefined` (NaN).
fn js_number_of(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_number(s),
        Some(array @ Value::Array(_)) => js_number(&js_string(array)),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// The TS code casts the parsed JSON to its interface without checking it: a field of another type is simply not
/// what the code expects. Here such a field reads as absent instead of failing the whole document.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// An id the services send as a string or a number, read as `String(id)`; a falsy one (0, '', false, null) is
/// absent, since every use tests it for truthiness first.
fn lenient_id<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let falsy = match &value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().map_or(true, |f| f == 0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(_) | Value::Object(_) => false,
    };
    Ok(if falsy { None } else { Some(js_string(&value)) })
}

/// A number the services may also send as text, read as the `*` of the TS reads it; null is absent (`??`).
fn lenient_number<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match &value {
        Value::Null => None,
        other => Some(js_number_of(Some(other))),
    })
}

/// `value?.trim() || undefined`.
fn trimmed(value: Option<&String>) -> Option<String> {
    value
        .map(|text| js_trim(text))
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// `value || undefined` for a string.
fn non_empty(value: Option<&String>) -> Option<&String> {
    value.filter(|text| !text.is_empty())
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// The stored Xbox credential: an `AccountTokens` record with `kind: 'msa'`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct XboxTokens {
    /// Always `"msa"`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// ISO: when the Microsoft account token expires.
    #[serde(default)]
    pub msa_expires_at: String,
    #[serde(default)]
    pub xsts_token: String,
    /// User hash: the `x=` part of the XBL3.0 authorization.
    #[serde(default)]
    pub uhs: String,
    /// XUID.
    #[serde(default)]
    pub xid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gamertag: Option<String>,
    /// ISO: XSTS `NotAfter`.
    #[serde(default)]
    pub xsts_not_after: String,
    /// Whatever else the stored record holds (`AccountTokens` is an open record); kept across a refresh.
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl XboxTokens {
    /// `tokens as XboxTokens`.
    pub fn from_account_tokens(tokens: &AccountTokens) -> anyhow::Result<Self> {
        Ok(serde_json::from_value(serde_json::to_value(tokens)?)?)
    }

    /// The record the token store keeps.
    pub fn to_account_tokens(&self) -> anyhow::Result<AccountTokens> {
        Ok(serde_json::from_value(serde_json::to_value(self)?)?)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MsaTokenResponse {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub access_token: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_in: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub error: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub error_description: Option<String>,
}

/// One entry of `XblTokenResponse.DisplayClaims.xui`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct XblXuiClaim {
    #[serde(
        default,
        deserialize_with = "lenient_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub uhs: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub xid: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub gtg: Option<String>,
}

/// `XblTokenResponse.DisplayClaims`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct XblDisplayClaims {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub xui: Option<Vec<XblXuiClaim>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct XblTokenResponse {
    #[serde(
        rename = "Token",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub token: Option<String>,
    #[serde(
        rename = "NotAfter",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub not_after: Option<String>,
    #[serde(
        rename = "DisplayClaims",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_claims: Option<XblDisplayClaims>,
}

/// One entry of `TitleHubTitle.images`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TitleHubImage {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub url: Option<String>,
    #[serde(
        rename = "type",
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub type_: Option<String>,
}

/// `TitleHubTitle.detail`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TitleHubDetail {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub publisher_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub developer_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub release_date: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub genres: Option<Vec<String>>,
}

/// `TitleHubTitle.titleHistory`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TitleHubTitleHistory {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_time_played: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TitleHubTitle {
    #[serde(
        default,
        deserialize_with = "lenient_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub title_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub pfn: Option<String>,
    // PORT-NOTE: not in the TS interface, which reads it through a cast (`(title as { productId?: string })`);
    // the `productId` decoration of the request adds it to every title.
    #[serde(
        default,
        deserialize_with = "lenient_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub product_id: Option<String>,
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
    pub devices: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_image: Option<String>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub images: Option<Vec<TitleHubImage>>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<TitleHubDetail>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub title_history: Option<TitleHubTitleHistory>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TitleHubResponse {
    /// Not lenient: the TS throws on a list it cannot walk, and the import fails. Read as absent, it would pass for
    /// an account that owns nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub titles: Option<Vec<TitleHubTitle>>,
}

/// One entry of a stat list: `value` is a string or a number.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserStat {
    #[serde(
        default,
        deserialize_with = "lenient_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub titleid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

/// One entry of `UserStatsResponse.statlistscollection`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserStatList {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub stats: Option<Vec<UserStat>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct UserStatsResponse {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub statlistscollection: Option<Vec<UserStatList>>,
}

/// The sites the sign-in window may show: Microsoft account sign-in and its helpers.
pub const XBOX_SITES: [&str; 5] = [
    "live.com",
    "microsoft.com",
    "microsoftonline.com",
    "msauth.net",
    "xbox.com",
];

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// The `code` of `https://login.live.com/oauth20_desktop.srf?code=M.C...&lc=...`.
pub fn code_from_redirect(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.host_str().unwrap_or("").to_lowercase() != "login.live.com"
        || !parsed.path().starts_with("/oauth20_desktop.srf")
    {
        return None;
    }
    let code = parsed
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.into_owned())?;
    // `code.length` counts UTF-16 units.
    (code.encode_utf16().count() > 8).then_some(code)
}

/// Playnite's title cleanup: PC/Windows suffixes and trademarks.
pub fn clean_xbox_title(name: &str) -> String {
    let name = PC_SUFFIX.replace_all(name, " ");
    let name = FOR_WINDOWS.replace(&name, "");
    let name = DASH_WINDOWS.replace(&name, "");
    let name = SPACES.replace_all(&name, " ");
    remove_trademarks(js_trim(&name))
}

fn image_of(title: &TitleHubTitle, types: &[&str]) -> Option<String> {
    let images = title.images.as_deref().unwrap_or(&[]);
    for wanted in types {
        let wanted = wanted.to_lowercase();
        let url = images
            .iter()
            .find(|image| {
                image
                    .type_
                    .as_ref()
                    .is_some_and(|kind| kind.to_lowercase() == wanted)
                    && non_empty(image.url.as_ref()).is_some()
            })
            .and_then(|image| image.url.clone());
        if url.is_some() {
            return url;
        }
    }
    None
}

/// Keep PC games with a package family name; `productId` and `titleId` become `extra` for the install URI.
pub fn map_title_history(
    data: &TitleHubResponse,
    minutes_by_title_id: Option<&HashMap<String, i64>>,
) -> Vec<OwnedGame> {
    let mut out: Vec<OwnedGame> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for title in data.titles.as_deref().unwrap_or(&[]) {
        let Some(pfn) = trimmed(title.pfn.as_ref()) else {
            continue;
        };
        if seen.contains(&pfn) {
            continue;
        }
        if title.type_.as_deref().unwrap_or("").to_lowercase() != "game" {
            continue;
        }
        if !title
            .devices
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .any(|device| device.to_lowercase() == "pc")
        {
            continue;
        }
        let name = clean_xbox_title(title.name.as_deref().unwrap_or(""));
        if name.is_empty() {
            continue;
        }
        seen.insert(pfn.clone());
        let title_id = non_empty(title.title_id.as_ref());
        let mut extra: IndexMap<String, Value> = IndexMap::new();
        if let Some(title_id) = title_id {
            extra.insert("titleId".to_string(), Value::String(title_id.clone()));
        }
        if let Some(product_id) = non_empty(title.product_id.as_ref()) {
            extra.insert("storeId".to_string(), Value::String(product_id.clone()));
        }
        let detail = title.detail.as_ref();
        let mut game = OwnedGame {
            external_id: pfn,
            title: name,
            cover_url: image_of(title, &["Poster", "BoxArt"]),
            hero_url: image_of(title, &["SuperHeroArt", "TitledHeroArt", "BrandedKeyArt"]),
            logo_url: image_of(title, &["Logo"]),
            icon_url: image_of(title, &["Tile"]).or_else(|| title.display_image.clone()),
            store_playtime_minutes: None,
            last_played_at: None,
            acquired_at: None,
            release_date: None,
            developer: trimmed(detail.and_then(|d| d.developer_name.as_ref())),
            publisher: trimmed(detail.and_then(|d| d.publisher_name.as_ref())),
            extra: Some(extra),
        };
        let release_date = detail.and_then(|d| d.release_date.as_deref()).unwrap_or("");
        if let Some(released) = RELEASE_DATE.captures(release_date) {
            game.release_date = Some(released[1].to_string());
        }
        let last = title
            .title_history
            .as_ref()
            .and_then(|history| non_empty(history.last_time_played.as_ref()));
        if let Some(at) = last.and_then(|last| date_parse_ms(last)) {
            if let Ok(iso) = iso_from_ms(at as f64) {
                game.last_played_at = Some(iso);
            }
        }
        let minutes = title_id
            .and_then(|id| minutes_by_title_id.and_then(|map| map.get(id)))
            .copied();
        if let Some(minutes) = minutes.filter(|m| *m != 0) {
            game.store_playtime_minutes = Some(minutes);
        }
        out.push(game);
    }
    out
}

pub fn parse_user_stats(data: &UserStatsResponse) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    for list in data.statlistscollection.as_deref().unwrap_or(&[]) {
        for stat in list.stats.as_deref().unwrap_or(&[]) {
            let minutes = js_number_of(stat.value.as_ref());
            if let Some(title_id) = non_empty(stat.titleid.as_ref()) {
                if minutes.is_finite() && minutes > 0.0 {
                    // Math.round: halves go up.
                    out.insert(title_id.clone(), (minutes + 0.5).floor() as i64);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

async fn msa_token(body: String) -> anyhow::Result<MsaTokenResponse> {
    api_json::<MsaTokenResponse>(
        TOKEN_URL,
        post_init(
            &[("Content-Type", "application/x-www-form-urlencoded")],
            body,
        ),
        token_options(),
    )
    .await
}

/// The Xbox Live part of `XboxTokens`: `xstsToken`, `uhs`, `xid`, `gamertag`, `xstsNotAfter`.
struct LiveTokens {
    xsts_token: String,
    uhs: String,
    xid: String,
    gamertag: Option<String>,
    xsts_not_after: String,
}

async fn xbox_live_tokens(access_token: &str) -> anyhow::Result<LiveTokens> {
    let headers = [
        ("Content-Type", "application/json"),
        ("x-xbl-contract-version", "1"),
    ];
    let user = api_json::<XblTokenResponse>(
        XBL_URL,
        post_init(
            &headers,
            json!({
                "RelyingParty": "http://auth.xboxlive.com",
                "TokenType": "JWT",
                "Properties": {
                    "AuthMethod": "RPS",
                    "SiteName": "user.auth.xboxlive.com",
                    "RpsTicket": format!("d={access_token}")
                }
            })
            .to_string(),
        ),
        store_options(),
    )
    .await?;
    let Some(user_token) = non_empty(user.token.as_ref()) else {
        anyhow::bail!(t_main("mainAccounts.token.xboxUser", None));
    };
    let xsts = api_json::<XblTokenResponse>(
        XSTS_URL,
        post_init(
            &headers,
            json!({
                "RelyingParty": "http://xboxlive.com",
                "TokenType": "JWT",
                "Properties": { "SandboxId": "RETAIL", "UserTokens": [user_token] }
            })
            .to_string(),
        ),
        store_options(),
    )
    .await?;
    let claim = xsts
        .display_claims
        .as_ref()
        .and_then(|claims| claims.xui.as_ref())
        .and_then(|xui| xui.first());
    let (Some(xsts_token), Some(uhs), Some(xid)) = (
        non_empty(xsts.token.as_ref()),
        claim.and_then(|c| non_empty(c.uhs.as_ref())),
        claim.and_then(|c| non_empty(c.xid.as_ref())),
    ) else {
        anyhow::bail!(t_main("mainAccounts.token.xsts", None));
    };
    let xsts_not_after = match xsts.not_after.clone() {
        Some(not_after) => not_after,
        None => iso_from_ms((now_ms() + 8 * 3_600_000) as f64)?,
    };
    Ok(LiveTokens {
        xsts_token: xsts_token.clone(),
        uhs: uhs.clone(),
        xid: xid.clone(),
        gamertag: claim.and_then(|c| c.gtg.clone()),
        xsts_not_after,
    })
}

pub async fn tokens_from_msa(
    data: &MsaTokenResponse,
    previous: Option<&XboxTokens>,
) -> anyhow::Result<XboxTokens> {
    let error = non_empty(data.error.as_ref());
    let access_token = match (error, non_empty(data.access_token.as_ref())) {
        (None, Some(access_token)) => access_token,
        _ => {
            let message = non_empty(data.error_description.as_ref())
                .or(error)
                .cloned()
                .unwrap_or_else(|| t_main("mainAccounts.token.microsoft", None));
            anyhow::bail!(message);
        }
    };
    let live = xbox_live_tokens(access_token).await?;
    Ok(XboxTokens {
        kind: "msa".to_string(),
        access_token: access_token.clone(),
        refresh_token: data
            .refresh_token
            .clone()
            .or_else(|| previous.map(|p| p.refresh_token.clone()))
            .unwrap_or_default(),
        msa_expires_at: iso_from_ms(now_ms() as f64 + data.expires_in.unwrap_or(3600.0) * 1000.0)?,
        xsts_token: live.xsts_token,
        uhs: live.uhs,
        xid: live.xid,
        gamertag: live.gamertag,
        xsts_not_after: live.xsts_not_after,
        extra: IndexMap::new(),
    })
}

/// The `Authorization` value of a service call.
fn authorization(tokens: &XboxTokens) -> String {
    format!("XBL3.0 x={};{}", tokens.uhs, tokens.xsts_token)
}

fn service_headers(authorization: &str) -> [(&str, &str); 4] {
    [
        ("Authorization", authorization),
        ("x-xbl-contract-version", "2"),
        ("Accept-Language", "en-US"),
        ("Content-Type", "application/json"),
    ]
}

/// `String(game.extra?.[key] ?? '')`.
fn extra_string(extra: Option<&IndexMap<String, Value>>, key: &str) -> String {
    match extra.and_then(|extra| extra.get(key)) {
        None | Some(Value::Null) => String::new(),
        Some(value) => js_string(value),
    }
}

// ---------------------------------------------------------------------------
// The account
// ---------------------------------------------------------------------------

/// What `renew` got before the refresh is complete.
enum Renewal {
    /// The Microsoft token still lived: only the Xbox Live tokens are new.
    Live(XboxTokens),
    /// The token endpoint's answer to the refresh token; the Xbox Live tokens are still to be fetched.
    Msa(MsaTokenResponse),
    /// Nothing to refresh with.
    Dead,
}

/// The Xbox app's `StoreAccount`.
#[derive(Debug, Clone, Copy, Default)]
pub struct XboxAccount;

impl XboxAccount {
    async fn fetch_stats(
        &self,
        tokens: &XboxTokens,
        title_ids: &[String],
        ctx: &AccountContext,
    ) -> anyhow::Result<HashMap<String, i64>> {
        let mut minutes: HashMap<String, i64> = HashMap::new();
        for batch in title_ids.chunks(STATS_BATCH) {
            let body = json!({
                "arrangebyfield": "xuid",
                "stats": batch
                    .iter()
                    .map(|titleid| json!({ "name": "MinutesPlayed", "titleid": titleid }))
                    .collect::<Vec<_>>(),
                "xuids": [tokens.xid]
            });
            let answer = api_json::<UserStatsResponse>(
                USERSTATS_URL,
                post_init(&service_headers(&authorization(tokens)), body.to_string()),
                // Optional data: the quick retries, not the owned import's slow ones.
                optional_call_options(),
            )
            .await;
            match answer {
                Ok(data) => minutes.extend(parse_user_stats(&data)),
                Err(err) => {
                    if err.downcast_ref::<SessionExpiredError>().is_some() {
                        return Err(err);
                    }
                    ctx.log.debug(format!(
                        "xbox: play time unavailable: {}",
                        describe_error(&err)
                    ));
                    break;
                }
            }
        }
        Ok(minutes)
    }

    /// The part of `refresh` whose failures go through `refresh_failure`.
    async fn renew(&self, t: &XboxTokens) -> anyhow::Result<Renewal> {
        if still_valid(&t.msa_expires_at) {
            let live = xbox_live_tokens(&t.access_token).await?;
            // `{ ...t, ...live }`: every Xbox Live field is replaced, the gamertag too when the claim has none.
            return Ok(Renewal::Live(XboxTokens {
                xsts_token: live.xsts_token,
                uhs: live.uhs,
                xid: live.xid,
                gamertag: live.gamertag,
                xsts_not_after: live.xsts_not_after,
                ..t.clone()
            }));
        }
        if t.refresh_token.is_empty() {
            return Ok(Renewal::Dead);
        }
        let data = msa_token(form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &t.refresh_token),
            ("scope", SCOPE),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
        ]))
        .await?;
        Ok(Renewal::Msa(data))
    }
}

#[async_trait]
impl StoreAccount for XboxAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Xbox
    }

    fn store_name(&self) -> String {
        "Xbox app".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.xbox", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let Some(code) = capture_code(win).await? else {
            return Ok(None);
        };
        let data = msa_token(form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("scope", SCOPE),
            ("client_id", CLIENT_ID),
            ("redirect_uri", REDIRECT_URI),
        ]))
        .await?;
        Ok(Some(
            tokens_from_msa(&data, None).await?.to_account_tokens()?,
        ))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        let t = XboxTokens::from_account_tokens(tokens)?;
        if still_valid(&t.xsts_not_after) {
            return Ok(Some(tokens.clone()));
        }
        match self.renew(&t).await {
            Ok(Renewal::Live(fresh)) => Ok(Some(fresh.to_account_tokens()?)),
            // Outside `refresh_failure`, as in the TS (`return tokensFromMsa(data, t)` is not awaited inside its
            // `try`): Microsoft has just accepted the credential, so an Xbox Live 401/403 here is an error that keeps
            // the sign-in, not a None that makes the service delete it.
            Ok(Renewal::Msa(data)) => Ok(Some(
                tokens_from_msa(&data, Some(&t))
                    .await?
                    .to_account_tokens()?,
            )),
            Ok(Renewal::Dead) => Ok(None),
            // Null for a rejected credential, the error itself for anything else.
            Err(err) => refresh_failure(err, "xbox", &ctx.log),
        }
    }

    async fn display_name(
        &self,
        tokens: &AccountTokens,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        let t = XboxTokens::from_account_tokens(tokens)?;
        Ok(t.gamertag.filter(|gamertag| !gamertag.is_empty()))
    }

    async fn fetch_owned(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let t = XboxTokens::from_account_tokens(tokens)?;
        let data = api_json::<TitleHubResponse>(
            &format!(
                "{TITLEHUB_URL}/users/xuid({})/titles/titlehistory/decoration/detail,image,gamepass,productId?maxItems=10000",
                encode_uri_component(&t.xid)
            ),
            get_init(&service_headers(&authorization(&t))),
            store_options(),
        )
        .await?;
        let mut games = map_title_history(&data, None);
        let title_ids: Vec<String> = games
            .iter()
            .map(|game| extra_string(game.extra.as_ref(), "titleId"))
            .filter(|id| !id.is_empty())
            .collect();
        let minutes = self.fetch_stats(&t, &title_ids, ctx).await?;
        for game in &mut games {
            let played = minutes
                .get(&extra_string(game.extra.as_ref(), "titleId"))
                .copied();
            if let Some(played) = played.filter(|m| *m != 0) {
                game.store_playtime_minutes = Some(played);
            }
        }
        ctx.log.info(format!(
            "xbox: {} owned PC game(s) from the title history ({} titles)",
            games.len(),
            data.titles.as_ref().map_or(0, Vec::len)
        ));
        Ok(games)
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        let store_id = extra_string(game.extra.as_ref(), "storeId");
        let store_id = js_trim(&store_id);
        if store_id.is_empty() || !store_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        Some(if client.installed {
            InstallSpec::Uri {
                uri: format!(
                    "msxbox://game/?productId={}",
                    encode_uri_component(store_id)
                ),
            }
        } else {
            InstallSpec::Uri {
                uri: format!(
                    "ms-windows-store://pdp/?ProductId={}",
                    encode_uri_component(store_id)
                ),
            }
        })
    }

    fn install_error(&self, _game: &Game, _client: &ClientInfo) -> Option<String> {
        Some(t_main("mainAccounts.install.xboxNoId", None))
    }
}

pub fn create_xbox_account() -> XboxAccount {
    XboxAccount
}

/// The TS module's `xboxAccount` singleton.
pub static XBOX_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_xbox_account()));

/// `xboxAccount`: the shared instance.
pub fn xbox_account() -> Arc<dyn StoreAccount> {
    XBOX_ACCOUNT.clone()
}
