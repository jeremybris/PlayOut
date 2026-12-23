// Steam account: web sign-in (store cookie session + the `webapi_token` the store page embeds for its own JS) and the
// API key + SteamID64 path from Settings > Metadata (docs/research/store-accounts.md §1). Owned games come from
// IPlayerService/GetOwnedGames; art from the public CDN.
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::FutureExt;
use indexmap::IndexMap;
use playout_shared::types::{ClientInfo, Game, OwnedGame, Settings, StoreSourceId};
use regex::Regex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use super::api::{api_json, ApiCallOptions};
use super::types::{
    describe_error, AccountContext, AccountTokens, AuthPage, AuthPageContext, AuthWindow,
    InstallSpec, StoreAccount, StoreUnavailableError,
};
use super::ubisoft::{extra_or_external_id, is_digits, js_string};
use crate::i18n::t_main;
use crate::logger::Logger;
use crate::providers::steam::{detect_steam, non_game_reason, parse_login_users};
use crate::util::fs::read_text_if_exists;

pub const STEAM_API: &str = "https://api.steampowered.com";
pub const STEAM_EXPLORE_URL: &str = "https://store.steampowered.com/explore/";
pub const STEAM_CDN: &str = "https://cdn.cloudflare.steamstatic.com/steam/apps";
/// The store's own per-user data (owned apps, wishlist) for its signed-in pages; read with the store's cookies.
pub const STEAM_USERDATA_URL: &str = "https://store.steampowered.com/dynamicstore/userdata/";

/// `Number(text)` for a string: blank is 0, anything that is not a number is NaN.
fn js_number_of_str(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let lower = trimmed.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix)
                .map(|n| n as f64)
                .unwrap_or(f64::NAN);
        }
    }
    match trimmed {
        "Infinity" | "+Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        // Rust also reads "inf", "nan" and "infinity", which JavaScript does not.
        _ if trimmed
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E')) =>
        {
            trimmed.parse::<f64>().unwrap_or(f64::NAN)
        }
        _ => f64::NAN,
    }
}

/// `Number(value)` of a JSON value.
fn js_number(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => js_number_of_str(text),
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        Value::Null => 0.0,
        Value::Array(items) if items.is_empty() => 0.0,
        _ => f64::NAN,
    }
}

/// `Number.isInteger(n) && n > 0`, as the id.
fn positive_integer(n: f64) -> Option<i64> {
    (n.is_finite() && n.fract() == 0.0 && n > 0.0 && n < 9.3e18).then_some(n as i64)
}

/// `/^\d{17}$/`.
fn is_steam_id64(text: &str) -> bool {
    text.len() == 17 && is_digits(text)
}

/// JavaScript truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The app ids the signed-in account owns (games and DLC) from the store's `dynamicstore/userdata` answer. `None`
/// when the answer lists none: a signed-out session answers with empty lists, which says nothing about what is
/// owned.
pub fn parse_owned_apps(data: &Value) -> Option<HashSet<i64>> {
    let raw = data.as_object()?.get("rgOwnedApps")?.as_array()?;
    let mut owned = HashSet::new();
    for id in raw {
        let n = match id {
            Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
            Value::String(text) => js_number_of_str(text),
            _ => f64::NAN,
        };
        if let Some(id) = positive_integer(n) {
            owned.insert(id);
        }
    }
    (!owned.is_empty()).then_some(owned)
}

const STEAM_ICON_CDN: &str =
    "https://cdn.cloudflare.steamstatic.com/steamcommunity/public/images/apps";
/// How long the optional "date added" answer may take (the owned list itself has already arrived).
const ACQUIRED_TIMEOUT_MS: u64 = 8_000;
/// Steam's first year (`Date.UTC(2004, 0, 1) / 1000`); `rtime_last_played` values before it are placeholders.
const MIN_LAST_PLAYED: f64 = 1_072_915_200.0;

/// Reads the store page's `application_config` element the way Playnite's SteamStoreService does.
pub const APPLICATION_CONFIG_SCRIPT: &str = r#"(() => { const e = document.getElementById("application_config"); return e ? { u: e.dataset.userinfo || "", c: e.dataset.store_user_config || "" } : null })()"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamWebTokens {
    pub steam_id64: String,
    pub account_name: String,
    pub webapi_token: String,
    pub captured_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamKeyTokens {
    pub steam_id64: String,
    pub api_key: String,
}

/// The Steam credential; `kind` is 'web' or 'apikey'.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum SteamTokens {
    #[serde(rename = "web")]
    Web(SteamWebTokens),
    #[serde(rename = "apikey")]
    Apikey(SteamKeyTokens),
}

impl SteamTokens {
    pub fn kind(&self) -> &'static str {
        match self {
            SteamTokens::Web(_) => "web",
            SteamTokens::Apikey(_) => "apikey",
        }
    }

    pub fn steam_id64(&self) -> &str {
        match self {
            SteamTokens::Web(web) => &web.steam_id64,
            SteamTokens::Apikey(key) => &key.steam_id64,
        }
    }
}

impl From<&SteamWebTokens> for AccountTokens {
    fn from(tokens: &SteamWebTokens) -> Self {
        AccountTokens::new("web")
            .with("steamId64", tokens.steam_id64.clone())
            .with("accountName", tokens.account_name.clone())
            .with("webapiToken", tokens.webapi_token.clone())
            .with("capturedAt", tokens.captured_at.clone())
    }
}

impl From<SteamWebTokens> for AccountTokens {
    fn from(tokens: SteamWebTokens) -> Self {
        AccountTokens::from(&tokens)
    }
}

impl From<&SteamKeyTokens> for AccountTokens {
    fn from(tokens: &SteamKeyTokens) -> Self {
        AccountTokens::new("apikey")
            .with("steamId64", tokens.steam_id64.clone())
            .with("apiKey", tokens.api_key.clone())
    }
}

impl From<SteamKeyTokens> for AccountTokens {
    fn from(tokens: SteamKeyTokens) -> Self {
        AccountTokens::from(&tokens)
    }
}

impl From<&SteamTokens> for AccountTokens {
    fn from(tokens: &SteamTokens) -> Self {
        match tokens {
            SteamTokens::Web(web) => web.into(),
            SteamTokens::Apikey(key) => key.into(),
        }
    }
}

impl From<SteamTokens> for AccountTokens {
    fn from(tokens: SteamTokens) -> Self {
        AccountTokens::from(&tokens)
    }
}

impl TryFrom<&AccountTokens> for SteamTokens {
    type Error = anyhow::Error;

    /// `tokens as SteamTokens`. PORT-NOTE: the TS cast was unchecked; a record that is not a Steam credential is
    /// an error here.
    fn try_from(tokens: &AccountTokens) -> Result<Self, Self::Error> {
        let text = |key: &str| -> String {
            tokens
                .get(key)
                .filter(|value| !value.is_null())
                .map(js_string)
                .unwrap_or_default()
        };
        match tokens.kind.as_str() {
            "web" => Ok(SteamTokens::Web(SteamWebTokens {
                steam_id64: text("steamId64"),
                account_name: text("accountName"),
                webapi_token: text("webapiToken"),
                captured_at: text("capturedAt"),
            })),
            "apikey" => Ok(SteamTokens::Apikey(SteamKeyTokens {
                steam_id64: text("steamId64"),
                api_key: text("apiKey"),
            })),
            other => Err(anyhow::anyhow!("not a Steam credential (kind '{other}')")),
        }
    }
}

/// A field of an API answer read the way the TypeScript used it: a value of another type is as if it were absent.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// `Number(value)`: a number, or a numeric string.
fn lenient_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    let number = js_number(&value);
    Ok((!number.is_nan()).then_some(number))
}

/// A list whose malformed entries are read as empty ones (they are skipped for their missing id).
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    let Value::Array(items) = value else {
        return Ok(None);
    };
    Ok(Some(
        items
            .into_iter()
            .map(|item| serde_json::from_value(item).unwrap_or_default())
            .collect(),
    ))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamOwnedApp {
    #[serde(
        default,
        deserialize_with = "lenient_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub appid: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub name: Option<String>,
    /// Minutes.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub playtime_forever: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub playtime_disconnected: Option<f64>,
    /// Unix seconds; 0 when never played.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub rtime_last_played: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub img_icon_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamOwnedResponseBody {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub game_count: Option<f64>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub games: Option<Vec<SteamOwnedApp>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamOwnedResponse {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub response: Option<SteamOwnedResponseBody>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamSharedLibraryApp {
    #[serde(
        default,
        deserialize_with = "lenient_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub appid: Option<f64>,
    /// uint64 ids, as strings or numbers.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub owner_steamids: Option<Vec<Value>>,
    /// Unix seconds: what the Steam client sorts by under "Date Added to Library".
    #[serde(
        default,
        deserialize_with = "lenient_number",
        skip_serializing_if = "Option::is_none"
    )]
    pub rt_time_acquired: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamSharedLibraryResponseBody {
    /// The account the answer is for (uint64 as a string).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_steamid: Option<Value>,
    #[serde(
        default,
        deserialize_with = "lenient_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub apps: Option<Vec<SteamSharedLibraryApp>>,
}

/// IFamilyGroupsService/GetSharedLibraryApps: the one Web API answer with the time an app joined a library.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SteamSharedLibraryResponse {
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub response: Option<SteamSharedLibraryResponseBody>,
}

/// The two data attributes of `<div id="application_config">`, as the capture script returns them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationConfig {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub c: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SteamWebIdentity {
    pub steam_id64: String,
    pub account_name: String,
    pub webapi_token: String,
}

/// Parse `data-userinfo` / `data-store_user_config`; `None` until the page shows a logged-in user with a token.
pub fn parse_application_config(raw: Option<&ApplicationConfig>) -> Option<SteamWebIdentity> {
    let raw = raw?;
    let mut user = json!({});
    let mut config = json!({});
    if !raw.u.is_empty() {
        user = serde_json::from_str(&raw.u).ok()?;
    }
    if !raw.c.is_empty() {
        config = serde_json::from_str(&raw.c).ok()?;
    }
    let token = config
        .get("webapi_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let steam_id64 = match user.get("steamid") {
        None => String::new(),
        Some(id) => js_string(id).trim().to_string(),
    };
    let logged_in = user.get("logged_in").is_some_and(js_truthy);
    if !logged_in || token.is_empty() || !is_steam_id64(&steam_id64) {
        return None;
    }
    Some(SteamWebIdentity {
        steam_id64,
        account_name: user
            .get("account_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string(),
        webapi_token: token,
    })
}

pub fn steam_cover_url(app_id: i64) -> String {
    format!("{STEAM_CDN}/{app_id}/library_600x900_2x.jpg")
}

fn unix_to_iso(seconds: Option<f64>) -> Option<String> {
    let seconds = seconds?;
    if seconds == 0.0 || !seconds.is_finite() || seconds < MIN_LAST_PLAYED {
        return None;
    }
    // PORT-NOTE: a time past what a Date can hold made `toISOString()` throw in TS; it is no date here.
    let millis = (seconds * 1000.0).trunc();
    if millis.abs() > 8.64e15 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|date| date.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

static TRADEMARKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[™®©]").expect("TRADEMARKS regex"));
static WHITESPACE_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\s\u{FEFF}]+").expect("WHITESPACE_RUN regex"));

/// GetOwnedGames -> OwnedGame[]: tools and redistributables dropped with the provider's rules, blank names dropped.
pub fn map_steam_owned(data: &SteamOwnedResponse) -> Vec<OwnedGame> {
    let mut out: Vec<OwnedGame> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let games = data
        .response
        .as_ref()
        .and_then(|response| response.games.as_deref())
        .unwrap_or(&[]);
    for app in games {
        let Some(app_id) = app.appid.and_then(positive_integer) else {
            continue;
        };
        if !seen.insert(app_id) {
            continue;
        }
        let name = TRADEMARKS.replace_all(app.name.as_deref().unwrap_or(""), "");
        let name = WHITESPACE_RUN.replace_all(&name, " ");
        let name = name.trim_matches(|c: char| c.is_whitespace() || c == '\u{FEFF}');
        if name.is_empty() {
            continue;
        }
        if non_game_reason(app_id, name, "").is_some() {
            continue;
        }
        // `Math.max(0, Math.round(a + b))`.
        let total = app.playtime_forever.unwrap_or(0.0) + app.playtime_disconnected.unwrap_or(0.0);
        let minutes = if total.is_finite() {
            ((total + 0.5).floor() as i64).max(0)
        } else {
            0
        };
        let mut game = OwnedGame {
            external_id: app_id.to_string(),
            title: name.to_string(),
            cover_url: Some(steam_cover_url(app_id)),
            hero_url: Some(format!("{STEAM_CDN}/{app_id}/library_hero.jpg")),
            logo_url: Some(format!("{STEAM_CDN}/{app_id}/logo.png")),
            store_playtime_minutes: (minutes > 0).then_some(minutes),
            last_played_at: unix_to_iso(app.rtime_last_played),
            extra: Some(IndexMap::from([("steamAppId".to_string(), json!(app_id))])),
            ..OwnedGame::default()
        };
        if let Some(icon) = app.img_icon_url.as_deref().filter(|icon| !icon.is_empty()) {
            game.icon_url = Some(format!("{STEAM_ICON_CDN}/{app_id}/{icon}.jpg"));
        }
        out.push(game);
    }
    out
}

/// The API-key credential from Settings > Metadata, when both values are set.
pub fn steam_key_tokens(settings: &Settings) -> Option<SteamKeyTokens> {
    let steam = &settings.scrapers.steam;
    let api_key = steam.api_key.trim();
    let steam_id64 = steam.steam_id64.trim();
    if api_key.is_empty() || !is_steam_id64(steam_id64) {
        return None;
    }
    Some(SteamKeyTokens {
        steam_id64: steam_id64.to_string(),
        api_key: api_key.to_string(),
    })
}

/// `buildUrl(base, params)` (scrapers/http): the parameters set on the URL's query, in order.
///
/// PORT-NOTE: written here over the `url` crate, with the parameters as pairs, so the order of this module's
/// queries is the order they are listed in.
fn build_url(base: &str, params: &[(&str, &str)]) -> String {
    match url::Url::parse(base) {
        Ok(mut url) => {
            url.query_pairs_mut().extend_pairs(params.iter().copied());
            url.to_string()
        }
        // The bases are this module's constants: never taken.
        Err(_) => base.to_string(),
    }
}

fn credential_param(tokens: &SteamTokens) -> (&'static str, &str) {
    match tokens {
        SteamTokens::Web(web) => ("access_token", web.webapi_token.as_str()),
        SteamTokens::Apikey(key) => ("key", key.api_key.as_str()),
    }
}

pub fn owned_games_url(tokens: &SteamTokens) -> String {
    build_url(
        &format!("{STEAM_API}/IPlayerService/GetOwnedGames/v1/"),
        &[
            credential_param(tokens),
            ("steamid", tokens.steam_id64()),
            ("format", "json"),
            ("include_appinfo", "true"),
            ("include_played_free_games", "true"),
            ("include_free_sub", "false"),
            ("language", "english"),
        ],
    )
}

/// The account's own library with the time each app joined it. Asked the way SteamDB's browser extension asks for
/// every user: family group 0 (Steam ignores the id for the account's own apps, in a Steam Family or not), and every
/// kind of app (`include_excluded`: games whose publisher opted out of family sharing; `include_non_games`,
/// `include_free`), so no owned game is left without its date. GET only; an API key is refused.
pub fn shared_library_url(tokens: &SteamWebTokens) -> String {
    build_url(
        &format!("{STEAM_API}/IFamilyGroupsService/GetSharedLibraryApps/v1/"),
        &[
            ("access_token", tokens.webapi_token.as_str()),
            ("family_groupid", "0"),
            ("include_own", "true"),
            ("include_excluded", "true"),
            ("include_free", "true"),
            ("include_non_games", "true"),
            ("format", "json"),
        ],
    )
}

/// App id -> when this account got it (ISO), from GetSharedLibraryApps. Only apps this account owns itself count (an
/// app lent by a family member carries that member's date); an app without owners listed is taken as the account's.
/// For an app the account and a family member both own, Steam does not say whose date it gives.
pub fn parse_acquired_times(
    data: &SteamSharedLibraryResponse,
    steam_id64: &str,
) -> IndexMap<i64, String> {
    let mut out = IndexMap::new();
    let Some(response) = data.response.as_ref() else {
        return out;
    };
    let Some(apps) = response.apps.as_ref() else {
        return out;
    };
    let me = match response.owner_steamid.as_ref().and_then(Value::as_str) {
        Some(answered_for) if is_steam_id64(answered_for) => answered_for,
        _ => steam_id64,
    };
    // A day's grace for a clock that runs behind; anything later is not a date this account got a game.
    let latest = chrono::Utc::now().timestamp_millis() as f64 / 1000.0 + 86_400.0;
    for app in apps {
        let Some(app_id) = app.appid.and_then(positive_integer) else {
            continue;
        };
        let owners: Vec<String> = app
            .owner_steamids
            .as_ref()
            .map(|owners| owners.iter().map(js_string).collect())
            .unwrap_or_default();
        if !owners.is_empty()
            && !owners.iter().any(|owner| owner == me)
            && !owners.iter().any(|owner| owner == steam_id64)
        {
            continue;
        }
        // `Number(undefined)` is NaN: an app without the time is skipped.
        let Some(seconds) = app.rt_time_acquired else {
            continue;
        };
        if !seconds.is_finite() || seconds > latest {
            continue;
        }
        if let Some(iso) = unix_to_iso(Some(seconds)) {
            out.insert(app_id, iso);
        }
    }
    out
}

/// Capture result of a store page load: the identity, or `Dead` when the page is the login form.
#[derive(Debug, Clone, PartialEq)]
enum PageOutcome {
    Identity(SteamWebIdentity),
    Dead,
}

/// The sites the sign-in window may show: the store, the login host and the community (Steam Guard pages).
pub const STEAM_SITES: [&str; 2] = ["steampowered.com", "steamcommunity.com"];

fn steam_sites() -> Vec<String> {
    STEAM_SITES.iter().map(|site| site.to_string()).collect()
}

/// Only the store's own documents are read: any other host (a footer link, a redirect elsewhere) is ignored.
pub fn is_store_page(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        parsed
            .host_str()
            .is_some_and(|host| host.eq_ignore_ascii_case("store.steampowered.com"))
    })
}

async fn read_store_page(ctx: AuthPageContext) -> anyhow::Result<Option<PageOutcome>> {
    if !ctx.loaded || !is_store_page(&ctx.url) {
        return Ok(None);
    }
    let path = url::Url::parse(&ctx.url)
        .map(|parsed| parsed.path().to_ascii_lowercase())
        .unwrap_or_default();
    if path.contains("/login") {
        return Ok(Some(PageOutcome::Dead));
    }
    let raw = ctx.execute_javascript(APPLICATION_CONFIG_SCRIPT).await?;
    let raw: Option<ApplicationConfig> = serde_json::from_value(raw).ok();
    Ok(parse_application_config(raw.as_ref()).map(PageOutcome::Identity))
}

async fn persona_from_login_users(steam_id64: String, log: Logger) -> Option<String> {
    let detection = detect_steam(Some(log)).await;
    let root = detection.root?;
    let text = read_text_if_exists(Path::new(&root).join("config").join("loginusers.vdf")).await?;
    parse_login_users(&text)
        .ok()?
        .into_iter()
        .find(|user| user.steam_id64 == steam_id64)
        .map(|user| user.account_name)
        .filter(|name| !name.is_empty())
}

/// `personaLookup` of [`SteamAccountOptions`].
pub type PersonaLookup =
    Arc<dyn Fn(String, Logger) -> BoxFuture<'static, Option<String>> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SteamAccountOptions {
    /// Injected for tests; defaults to the loginusers.vdf lookup through the Steam client folder.
    pub persona_lookup: Option<PersonaLookup>,
}

/// The Steam store module.
#[derive(Clone)]
pub struct SteamAccount {
    persona_lookup: PersonaLookup,
}

impl SteamAccount {
    async fn fetch_owned_with(
        &self,
        tokens: &SteamTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let data: Value = api_json(
            &owned_games_url(tokens),
            Default::default(),
            ApiCallOptions::store("Steam"),
        )
        .await?;
        // `{"response":{}}` is Steam's answer for a private profile and for an API hiccup: no information, not an
        // empty library. Failing keeps the merge from deleting every owned record.
        let response = data.get("response");
        if !response
            .and_then(|response| response.get("games"))
            .is_some_and(Value::is_array)
        {
            return Err(anyhow::anyhow!(t_main(
                "mainAccounts.unavailable.noGamesList",
                None
            )));
        }
        let game_count = response
            .and_then(|response| response.get("game_count"))
            .filter(|count| !count.is_null())
            .map(js_string)
            .unwrap_or_else(|| "?".to_string());
        let parsed: SteamOwnedResponse = serde_json::from_value(data)?;
        let mut owned = map_steam_owned(&parsed);
        ctx.log.info(format!(
            "steam: {} owned game(s) ({game_count} listed)",
            owned.len()
        ));
        if let SteamTokens::Web(web) = tokens {
            self.add_acquired_times(&mut owned, web, ctx).await;
        }
        Ok(owned)
    }

    /// Steam's "Date Added to Library" for each owned game (OwnedGame.acquiredAt). GetOwnedGames has no such date;
    /// the family library answer does, and only for the web sign-in (an API key is refused there). Optional: any
    /// failure leaves the games without the date and the import as it was, and never ends the session. One short
    /// attempt and one retry, so a slow answer cannot hold the library back.
    async fn add_acquired_times(
        &self,
        owned: &mut [OwnedGame],
        tokens: &SteamWebTokens,
        ctx: &AccountContext,
    ) {
        let answer: anyhow::Result<SteamSharedLibraryResponse> = api_json(
            &shared_library_url(tokens),
            Default::default(),
            ApiCallOptions {
                store: "Steam".to_string(),
                timeout_ms: Some(ACQUIRED_TIMEOUT_MS),
                retries: Some(1),
                delays_ms: Some(vec![500]),
                ..ApiCallOptions::default()
            },
        )
        .await;
        match answer {
            Ok(data) => {
                let times = parse_acquired_times(&data, &tokens.steam_id64);
                let mut dated = 0;
                for game in owned.iter_mut() {
                    // `Number(game.externalId)`.
                    let Some(at) = positive_integer(js_number_of_str(&game.external_id))
                        .and_then(|app_id| times.get(&app_id))
                    else {
                        continue;
                    };
                    game.acquired_at = Some(at.clone());
                    dated += 1;
                }
                let line = format!(
                    "steam: date added known for {dated} of {} owned game(s)",
                    owned.len()
                );
                if dated == 0 && !owned.is_empty() {
                    ctx.log.warn(format!(
                        "{line}; \"Recently added\" keeps the order PlayOut found them in"
                    ));
                } else {
                    ctx.log.info(line);
                }
            }
            Err(err) => ctx.log.warn(format!(
                "steam: the dates games were added could not be read: {}",
                describe_error(&err)
            )),
        }
    }
}

#[async_trait]
impl StoreAccount for SteamAccount {
    fn source(&self) -> StoreSourceId {
        StoreSourceId::Steam
    }

    fn store_name(&self) -> String {
        "Steam".to_string()
    }

    fn supported(&self) -> bool {
        true
    }

    fn confirm_message(&self) -> String {
        t_main("mainAccounts.confirm.steam", None)
    }

    async fn sign_in(
        &self,
        win: &dyn AuthWindow,
        _ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        // The login page is skipped on purpose: the capture waits for the first store page of a signed-in user.
        let outcome = win
            .run(AuthPage {
                url: STEAM_EXPLORE_URL.to_string(),
                allowed_sites: Some(steam_sites()),
                on_navigate: Some(Arc::new(|ctx: AuthPageContext| {
                    async move {
                        let result = read_store_page(ctx).await?;
                        Ok::<_, anyhow::Error>(
                            result.filter(|outcome| matches!(outcome, PageOutcome::Identity(_))),
                        )
                    }
                    .boxed()
                })),
                ..AuthPage::default()
            })
            .await?;
        let Some(PageOutcome::Identity(identity)) = outcome else {
            return Ok(None);
        };
        Ok(Some(
            SteamWebTokens {
                steam_id64: identity.steam_id64,
                account_name: identity.account_name,
                webapi_token: identity.webapi_token,
                captured_at: now_iso(),
            }
            .into(),
        ))
    }

    async fn refresh(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<AccountTokens>> {
        if tokens.kind != "web" {
            return Ok(Some(tokens.clone()));
        }
        // A hidden load of the store on the same partition re-mints the short-lived webapi_token; landing on the
        // login page means the cookie session is gone. No capture at all (offline, a slow store, the 20 s timeout)
        // says nothing about the session, so the credential is kept and the import retried later.
        let outcome = ctx
            .hidden
            .run(AuthPage {
                url: STEAM_EXPLORE_URL.to_string(),
                allowed_sites: Some(steam_sites()),
                on_navigate: Some(Arc::new(|ctx: AuthPageContext| {
                    read_store_page(ctx).boxed()
                })),
                ..AuthPage::default()
            })
            .await?;
        let identity = match outcome {
            None => {
                return Err(StoreUnavailableError::new(
                    "Steam",
                    Some(&t_main("mainAccounts.unavailable.storePage", None)),
                )
                .into())
            }
            Some(PageOutcome::Dead) => return Ok(None),
            Some(PageOutcome::Identity(identity)) => identity,
        };
        // `{ ...tokens, kind: 'web', ...identity, capturedAt }`: anything else the record holds stays.
        let mut next = tokens.clone();
        next.set("kind", "web");
        next.set("steamId64", identity.steam_id64);
        next.set("accountName", identity.account_name);
        next.set("webapiToken", identity.webapi_token);
        next.set("capturedAt", now_iso());
        Ok(Some(next))
    }

    async fn display_name(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Option<String>> {
        let key = match SteamTokens::try_from(tokens)? {
            SteamTokens::Web(web) => {
                return Ok(Some(if web.account_name.is_empty() {
                    web.steam_id64
                } else {
                    web.account_name
                }))
            }
            SteamTokens::Apikey(key) => key,
        };
        let summaries: anyhow::Result<Value> = api_json(
            &build_url(
                &format!("{STEAM_API}/ISteamUser/GetPlayerSummaries/v2/"),
                &[
                    ("key", key.api_key.as_str()),
                    ("steamids", key.steam_id64.as_str()),
                ],
            ),
            Default::default(),
            ApiCallOptions::store("Steam"),
        )
        .await;
        match summaries {
            Ok(data) => {
                let persona = data
                    .get("response")
                    .and_then(|response| response.get("players"))
                    .and_then(|players| players.get(0))
                    .and_then(|player| player.get("personaname"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|persona| !persona.is_empty());
                if let Some(persona) = persona {
                    return Ok(Some(format!("{persona} (API key)")));
                }
            }
            Err(err) => ctx.log.debug(format!(
                "steam: GetPlayerSummaries failed: {}",
                describe_error(&err)
            )),
        }
        let persona = (self.persona_lookup)(key.steam_id64.clone(), ctx.log.clone()).await;
        Ok(Some(format!(
            "{} (API key)",
            persona.unwrap_or(key.steam_id64)
        )))
    }

    async fn fetch_owned(
        &self,
        tokens: &AccountTokens,
        ctx: &AccountContext,
    ) -> anyhow::Result<Vec<OwnedGame>> {
        let tokens = SteamTokens::try_from(tokens)?;
        self.fetch_owned_with(&tokens, ctx).await
    }

    fn install_spec(&self, game: &Game, client: &ClientInfo) -> Option<InstallSpec> {
        // Without the client the URI would land in Windows' "pick an app" prompt and nothing could ever confirm.
        if !client.installed {
            return None;
        }
        let app_id = extra_or_external_id(game, "steamAppId");
        is_digits(&app_id).then(|| InstallSpec::Uri {
            uri: format!("steam://install/{app_id}"),
        })
    }

    fn install_error(&self, _game: &Game, client: &ClientInfo) -> Option<String> {
        Some(if client.installed {
            t_main("mainAccounts.install.steamNoId", None)
        } else {
            t_main("mainAccounts.install.steamMissing", None)
        })
    }
}

pub fn create_steam_account(options: SteamAccountOptions) -> SteamAccount {
    SteamAccount {
        persona_lookup: options.persona_lookup.unwrap_or_else(|| {
            Arc::new(|steam_id64: String, log: Logger| {
                persona_from_login_users(steam_id64, log).boxed()
            })
        }),
    }
}

/// TS `export const steamAccount = createSteamAccount()`.
pub static STEAM_ACCOUNT: LazyLock<Arc<dyn StoreAccount>> =
    LazyLock::new(|| Arc::new(create_steam_account(SteamAccountOptions::default())));

/// `steamAccount`: the shared instance.
pub fn steam_account() -> Arc<dyn StoreAccount> {
    STEAM_ACCOUNT.clone()
}
