// Credential tests for Settings > Metadata (testCredentials): one cheap request per service with the values the
// user just typed, classified as valid / invalid / unchecked. Only an answer that is unambiguously about the
// credentials is `invalid`; offline, timeouts, rate limits, server errors and proxy or Cloudflare pages are
// `unchecked`, so a bad network never tells the user their key is wrong.
//
// The tests bypass the scrapers' shared rate limiters and gates on purpose: those queue requests in order, so a
// test behind a running library scan would wait for minutes, and `timeoutMs` only covers the request itself. One
// user-triggered request per edit does not threaten any service's limit. No retries, for the same reason.

use std::sync::LazyLock;

use playout_shared::translate_vars;
use playout_shared::types::{
    CredentialCheck, CredentialCheckStatus, CredentialService, IgdbCredentials,
    RetroachievementsCredentials, ScreenscraperCredentials, ServiceCredentials, SteamCredentials,
    SteamgriddbCredentials, ThegamesdbCredentials,
};
use regex::Regex;
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::achievements::retroachievements::{ra_profile, CallOptions, RaAuthError, RaCredentials};
use crate::i18n::t_main;
use crate::scrapers::http::{
    build_url, http_json, http_text, service_error, HttpError, HttpOptions, RequestInit,
};
use crate::scrapers::igdb::TWITCH_TOKEN_URL;
use crate::scrapers::igdb_login::IGDB_LOGIN;
use crate::scrapers::screenscraper::{SCREENSCRAPER_BASE_URL, SCREENSCRAPER_SOFTNAME};
use crate::scrapers::steamgriddb::SGDB_BASE_URL;
use crate::scrapers::thegamesdb::TGDB_BASE_URL;
use crate::util::text::js_trim;

const STEAM_WEB_API: &str = "https://api.steampowered.com";
const TWITCH_REVOKE_URL: &str = "https://id.twitch.tv/oauth2/revoke";
/// Portal 2: present on SteamGridDB, so a working key gets a 200.
const SGDB_PROBE_APP_ID: u32 = 620;
/// A long-standing public Steam account, used to check a Web API key before the user's SteamID64 is entered.
const STEAM_PROBE_ID64: &str = "76561197960287930";
static STEAM_ID64: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]{17}$").expect("static regex"));

/// `{ retries: 0, timeoutMs: 10_000 }`.
fn request() -> HttpOptions {
    HttpOptions {
        retries: Some(0),
        timeout_ms: Some(10_000),
        ..Default::default()
    }
}

fn name_of(service: CredentialService) -> &'static str {
    match service {
        CredentialService::Steamgriddb => "SteamGridDB",
        CredentialService::Igdb => "IGDB",
        CredentialService::Screenscraper => "ScreenScraper",
        CredentialService::Thegamesdb => "TheGamesDB",
        CredentialService::Steam => "Steam",
        CredentialService::Retroachievements => "RetroAchievements",
    }
}

/// JS `text.length`: UTF-16 code units.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS `text.slice(0, max)`: the first `max` UTF-16 code units.
fn utf16_prefix(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

/// Test one service's credentials. Never throws: every failure becomes an `unchecked` result.
pub async fn test_credentials(
    service: CredentialService,
    credentials: ServiceCredentials,
) -> CredentialCheck {
    let result = check(service, &credentials).await;
    // Error texts from fetch or a service can echo what was sent; the message is shown on screen, so mask every
    // key, secret and password that appears in it, whatever path produced it. (User names and SteamID64s are not
    // secret, and masking a short value could garble the sentence's own words; keys and secrets are long.)
    let mut message = result.message;
    // The fields as TS's Object.entries saw them: the stored names, in order.
    let fields = match serde_json::to_value(&credentials) {
        Ok(Value::Object(fields)) => fields,
        _ => Map::new(),
    };
    for (field, value) in &fields {
        if field == "user" || field == "steamId64" || field == "username" {
            continue;
        }
        let Some(value) = value.as_str() else {
            continue;
        };
        let secret = js_trim(value);
        if utf16_len(secret) >= 8 {
            message = message.replace(secret, "***");
        }
    }
    CredentialCheck {
        status: result.status,
        message,
    }
}

async fn check(service: CredentialService, credentials: &ServiceCredentials) -> CredentialCheck {
    // PORT-NOTE: TS cast the fields to the service's shape and caught whatever a wrong shape threw; here the
    // credentials name their service, and a pair that disagrees is the same "unexpected error".
    match (service, credentials) {
        (CredentialService::Steamgriddb, ServiceCredentials::Steamgriddb(c)) => {
            check_steam_grid_db(c).await
        }
        (CredentialService::Igdb, ServiceCredentials::Igdb(c)) => check_igdb(c).await,
        (CredentialService::Screenscraper, ServiceCredentials::Screenscraper(c)) => {
            check_screen_scraper(c).await
        }
        (CredentialService::Thegamesdb, ServiceCredentials::Thegamesdb(c)) => {
            check_the_games_db(c).await
        }
        (CredentialService::Steam, ServiceCredentials::Steam(c)) => check_steam(c).await,
        (CredentialService::Retroachievements, ServiceCredentials::Retroachievements(c)) => {
            check_retro_achievements(c).await
        }
        _ => cannot_check(service, &Failure::Unexpected),
    }
}

fn valid(message: String) -> CredentialCheck {
    CredentialCheck {
        status: CredentialCheckStatus::Valid,
        message,
    }
}

fn invalid(message: String) -> CredentialCheck {
    CredentialCheck {
        status: CredentialCheckStatus::Invalid,
        message,
    }
}

fn unchecked(message: String) -> CredentialCheck {
    CredentialCheck {
        status: CredentialCheckStatus::Unchecked,
        message,
    }
}

/// Why a check gave no answer about the credentials.
enum Failure {
    /// The request failed: the reason comes from serviceError's wording.
    Http(HttpError),
    /// A reason this module words itself; safe to show (TS `CheckError`).
    Check(String),
    /// Anything else. Not quoted: a header error, for one, repeats the header value, which holds the key.
    Unexpected,
}

impl Failure {
    fn check(key: &str) -> Failure {
        Failure::Check(t_main(key, None))
    }

    fn of(err: anyhow::Error) -> Failure {
        match err.downcast::<HttpError>() {
            Ok(http) => Failure::Http(http),
            Err(_) => Failure::Unexpected,
        }
    }
}

/// The service could not answer about the credentials; the reason comes from serviceError's wording. Other errors
/// are not quoted: undici's header errors, for one, repeat the header value, which holds the key.
fn cannot_check(service: CredentialService, failure: &Failure) -> CredentialCheck {
    let name = name_of(service);
    let reason = match failure {
        Failure::Http(err) => {
            let message = service_error(name, err, None).to_string();
            // `.slice(name.length + 2)`: the text after "<service>: ".
            message
                .get(name.len() + 2..)
                .map(str::to_string)
                .unwrap_or_default()
        }
        Failure::Check(message) => message.clone(),
        Failure::Unexpected => t_main("mainScrapers.check.unexpectedError", None),
    };
    unchecked(t_main(
        "mainScrapers.check.cannotCheck",
        Some(&translate_vars! { "service" => name, "reason" => reason }),
    ))
}

fn parse_json(text: Option<&str>) -> Option<Value> {
    let text = text.filter(|t| !t.is_empty())?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).ok()
}

fn record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// JS `String(value)` of a JSON value that is not an object.
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                match n.as_f64() {
                    Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                        (f as i64).to_string()
                    }
                    Some(f) => f.to_string(),
                    None => n.to_string(),
                }
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    js_string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// `new URLSearchParams(fields).toString()`.
fn form_body(fields: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in fields {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

/// `{ method: 'POST', headers: { 'content-type': 'application/x-www-form-urlencoded' }, body }`.
fn form_post(body: String) -> RequestInit {
    RequestInit {
        method: Some("POST".to_string()),
        headers: [(
            "content-type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )]
        .into_iter()
        .collect(),
        body: Some(body.into()),
        ..Default::default()
    }
}

async fn get_json(url: &str, init: RequestInit) -> anyhow::Result<Value> {
    http_json::<Value>(url, init, request())
        .await
        .map_err(anyhow::Error::from)
}

async fn get_text(url: &str, init: RequestInit) -> anyhow::Result<String> {
    http_text(url, init, request())
        .await
        .map_err(anyhow::Error::from)
}

// --- SteamGridDB: Bearer key on a small game lookup ---------------------------------------------------------------

async fn check_steam_grid_db(credentials: &SteamgriddbCredentials) -> CredentialCheck {
    let key = js_trim(&credentials.api_key);
    if key.is_empty() {
        return unchecked(t_main("mainScrapers.sgdb.enterKey", None));
    }
    // The key goes into a header, which can't carry spaces, line breaks or invisible characters (a zero-width space
    // copied from a web page): fetch would refuse before SteamGridDB sees it, and the scraper would fail the same way.
    if !key.chars().all(|c| ('\u{21}'..='\u{7e}').contains(&c)) {
        return invalid(t_main("mainScrapers.sgdb.badCharacters", None));
    }
    let answer = get_json(
        &format!("{SGDB_BASE_URL}/games/steam/{SGDB_PROBE_APP_ID}"),
        RequestInit {
            headers: [("Authorization".to_string(), format!("Bearer {key}"))]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    )
    .await;
    match answer {
        Ok(body) => {
            if record(Some(&body)).and_then(|b| b.get("success")) == Some(&Value::Bool(true)) {
                return valid(t_main("mainScrapers.sgdb.works", None));
            }
            cannot_check(
                CredentialService::Steamgriddb,
                &Failure::check("mainScrapers.check.unexpectedResponse"),
            )
        }
        Err(err) => {
            if let Some(http) = err.downcast_ref::<HttpError>() {
                // Only SteamGridDB's own JSON verdict counts: Cloudflare answers 403 with an HTML page for its own
                // reasons.
                let parsed = parse_json(http.body.as_deref());
                if let Some(body) = record(parsed.as_ref()) {
                    if body.get("success") == Some(&Value::Bool(false)) {
                        let status = http.status as i64;
                        if status == 401 || status == 403 {
                            let reason = body
                                .get("errors")
                                .and_then(Value::as_array)
                                .and_then(|errors| errors.first())
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| t_main("mainScrapers.sgdb.rejected", None));
                            return invalid(t_main(
                                "mainScrapers.sgdb.doesNotWork",
                                Some(&translate_vars! { "reason" => reason }),
                            ));
                        }
                        // Auth is checked before the lookup, so SteamGridDB's own 404 still means the key was
                        // accepted.
                        if status == 404 {
                            return valid(t_main("mainScrapers.sgdb.works", None));
                        }
                    }
                }
            }
            cannot_check(CredentialService::Steamgriddb, &Failure::of(err))
        }
    }
}

// --- IGDB: Twitch client-credentials token ------------------------------------------------------------------------

async fn check_igdb(credentials: &IgdbCredentials) -> CredentialCheck {
    let id = js_trim(&credentials.client_id);
    let secret = js_trim(&credentials.client_secret);
    if id.is_empty() || secret.is_empty() {
        return unchecked(t_main("mainScrapers.igdb.enterBoth", None));
    }
    let answer = get_json(
        TWITCH_TOKEN_URL,
        form_post(form_body(&[
            ("client_id", id),
            ("client_secret", secret),
            ("grant_type", "client_credentials"),
        ])),
    )
    .await;
    let token = match answer {
        Ok(body) => {
            let token = record(Some(&body))
                .and_then(|b| b.get("access_token"))
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string);
            match token {
                Some(token) => token,
                None => {
                    return cannot_check(
                        CredentialService::Igdb,
                        &Failure::check("mainScrapers.igdb.unexpectedTwitch"),
                    )
                }
            }
        }
        Err(err) => {
            // Twitch answers 400 "invalid client" for an unknown id and 403 "invalid client secret" for a wrong
            // secret, always as JSON with a message.
            if let Some(http) = err.downcast_ref::<HttpError>() {
                let parsed = parse_json(http.body.as_deref());
                if [400, 401, 403].contains(&(http.status as i64))
                    && record(parsed.as_ref())
                        .and_then(|b| b.get("message"))
                        .is_some_and(Value::is_string)
                {
                    return invalid(t_main("mainScrapers.igdb.rejected", None));
                }
            }
            return cannot_check(CredentialService::Igdb, &Failure::of(err));
        }
    };
    // The scraper mints its own token; don't leave this one outstanding against the app's token allowance.
    let revoke = form_post(form_body(&[("client_id", id), ("token", &token)]));
    tokio::spawn(async move {
        let asked = get_text(TWITCH_REVOKE_URL, revoke);
        let _ = crate::main_process::catch_panic_async(asked).await;
    });
    // Working credentials lift a refusal of them (Settings' IGDB row, the scraper and review scores ask again).
    IGDB_LOGIN.accept(id, secret);
    valid(t_main("mainScrapers.igdb.works", None))
}

// --- ScreenScraper: account info (user + developer) or server info (developer only) -------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScreenScraperLogin {
    Developer,
    User,
}

static SS_LOGIN_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)erreur de login").expect("static regex"));
static SS_DEVELOPER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)developpeur").expect("static regex"));
static SS_USER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)utilisateur|membre").expect("static regex"));

/// Which login ScreenScraper's plain-text error names, with or without accents ("développeur" / "developpeur").
fn screen_scraper_login_error(text: Option<&str>) -> Option<ScreenScraperLogin> {
    let text = text.filter(|t| !t.is_empty())?;
    let plain: String = text
        .nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect();
    if !SS_LOGIN_ERROR.is_match(&plain) {
        return None;
    }
    if SS_DEVELOPER.is_match(&plain) {
        return Some(ScreenScraperLogin::Developer);
    }
    if SS_USER.is_match(&plain) {
        return Some(ScreenScraperLogin::User);
    }
    None
}

enum ScreenScraperOutcome {
    Ok(Map<String, Value>),
    Login(ScreenScraperLogin),
    Error(Failure),
}

async fn screen_scraper_call(endpoint: &str, params: &[(&str, &str)]) -> ScreenScraperOutcome {
    let query: Vec<_> = [("softname", SCREENSCRAPER_SOFTNAME), ("output", "json")]
        .into_iter()
        .chain(params.iter().copied())
        .map(|(name, value)| (name, value.into()))
        .collect();
    let url = match build_url(&format!("{SCREENSCRAPER_BASE_URL}/{endpoint}"), &query) {
        Ok(url) => url,
        Err(_) => return ScreenScraperOutcome::Error(Failure::Unexpected),
    };
    let text = match get_text(&url, RequestInit::default()).await {
        Ok(text) => text,
        Err(err) => {
            let login = err
                .downcast_ref::<HttpError>()
                .and_then(|http| screen_scraper_login_error(http.body.as_deref()));
            return match login {
                Some(login) => ScreenScraperOutcome::Login(login),
                None => ScreenScraperOutcome::Error(Failure::of(err)),
            };
        }
    };
    // Login errors also arrive as a plain-text 200 under an application/json content type.
    if let Some(login) = screen_scraper_login_error(Some(&text)) {
        return ScreenScraperOutcome::Login(login);
    }
    let parsed = parse_json(Some(&text));
    let body = record(record(parsed.as_ref()).and_then(|b| b.get("response")));
    match body {
        Some(body) => ScreenScraperOutcome::Ok(body.clone()),
        None => ScreenScraperOutcome::Error(Failure::check("mainScrapers.check.unreadable")),
    }
}

async fn check_screen_scraper(credentials: &ScreenscraperCredentials) -> CredentialCheck {
    let dev_id = js_trim(&credentials.dev_id);
    let dev_password = js_trim(&credentials.dev_password);
    let user = js_trim(&credentials.user);
    // Same trimming as the scraper: the password is sent as typed.
    let password = credentials.password.as_str();
    if dev_id.is_empty() || dev_password.is_empty() {
        return unchecked(t_main("mainScrapers.ss.needDev", None));
    }
    if user.is_empty() != password.is_empty() {
        return unchecked(t_main("mainScrapers.ss.enterBoth", None));
    }
    let dev = [("devid", dev_id), ("devpassword", dev_password)];

    if user.is_empty() {
        return match screen_scraper_call("ssinfraInfos.php", &dev).await {
            ScreenScraperOutcome::Ok(_) => valid(t_main("mainScrapers.ss.devWorks", None)),
            ScreenScraperOutcome::Login(_) => invalid(t_main("mainScrapers.ss.devRejected", None)),
            ScreenScraperOutcome::Error(failure) => {
                cannot_check(CredentialService::Screenscraper, &failure)
            }
        };
    }

    let outcome = screen_scraper_call(
        "ssuserInfos.php",
        &[dev[0], dev[1], ("ssid", user), ("sspassword", password)],
    )
    .await;
    let login = match outcome {
        ScreenScraperOutcome::Ok(body) => {
            return match record(body.get("ssuser")) {
                Some(ssuser) => {
                    // `String(ssuser.niveau ?? '') !== '0' && ssuser.id !== undefined`
                    let level = match ssuser.get("niveau") {
                        None | Some(Value::Null) => String::new(),
                        Some(value) => js_string(value),
                    };
                    if level != "0" && ssuser.contains_key("id") {
                        valid(t_main("mainScrapers.ss.bothWork", None))
                    } else {
                        invalid(t_main("mainScrapers.ss.userRejected", None))
                    }
                }
                None => cannot_check(
                    CredentialService::Screenscraper,
                    &Failure::check("mainScrapers.check.unreadable"),
                ),
            };
        }
        ScreenScraperOutcome::Error(failure) => {
            return cannot_check(CredentialService::Screenscraper, &failure)
        }
        ScreenScraperOutcome::Login(login) => login,
    };
    if login == ScreenScraperLogin::Developer {
        return invalid(t_main("mainScrapers.ss.devRejected", None));
    }
    // ssuserInfos names the user login even when the developer pair is the wrong one: ask about that pair alone.
    match screen_scraper_call("ssinfraInfos.php", &dev).await {
        ScreenScraperOutcome::Login(_) => invalid(t_main("mainScrapers.ss.devRejected", None)),
        ScreenScraperOutcome::Error(failure) => {
            cannot_check(CredentialService::Screenscraper, &failure)
        }
        ScreenScraperOutcome::Ok(_) => invalid(t_main("mainScrapers.ss.userRejected", None)),
    }
}

// --- TheGamesDB: one platform record (costs one request of the monthly allowance) ---------------------------------

static TGDB_INVALID_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)invalid api key").expect("static regex"));

async fn check_the_games_db(credentials: &ThegamesdbCredentials) -> CredentialCheck {
    let key = js_trim(&credentials.api_key);
    // An empty key gets an undocumented 418 instead of an answer about the key.
    if key.is_empty() {
        return unchecked(t_main("mainScrapers.tgdb.enterKey", None));
    }
    let url = match build_url(
        &format!("{TGDB_BASE_URL}/v1/Platforms/ByPlatformID"),
        &[("apikey", key.into()), ("id", 1.into())],
    ) {
        Ok(url) => url,
        Err(_) => return cannot_check(CredentialService::Thegamesdb, &Failure::Unexpected),
    };
    match get_json(&url, RequestInit::default()).await {
        Ok(body) => {
            let body = record(Some(&body));
            let Some(remaining) = body
                .and_then(|b| b.get("remaining_monthly_allowance"))
                .and_then(Value::as_f64)
            else {
                return cannot_check(
                    CredentialService::Thegamesdb,
                    &Failure::check("mainScrapers.check.unexpectedResponse"),
                );
            };
            let left = remaining
                + body
                    .and_then(|b| b.get("extra_allowance"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
            if left > 0.0 {
                valid(t_main(
                    "mainScrapers.tgdb.worksLeft",
                    Some(&translate_vars! { "left" => left }),
                ))
            } else {
                valid(t_main("mainScrapers.tgdb.worksUsedUp", None))
            }
        }
        Err(err) => {
            if let Some(http) = err.downcast_ref::<HttpError>() {
                if http.status as i64 == 403 {
                    let parsed = parse_json(http.body.as_deref());
                    let status = record(parsed.as_ref())
                        .and_then(|b| b.get("status"))
                        .and_then(Value::as_str);
                    if let Some(status) = status {
                        return if TGDB_INVALID_KEY.is_match(status) {
                            invalid(t_main("mainScrapers.tgdb.invalid", None))
                        } else {
                            unchecked(t_main("mainScrapers.tgdb.refused", None))
                        };
                    }
                }
            }
            cannot_check(CredentialService::Thegamesdb, &Failure::of(err))
        }
    }
}

// --- Steam: player summary for the SteamID64 (or a public account while it is still empty) ------------------------

static STEAM_DENIED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)access is denied|verify your").expect("static regex"));

async fn check_steam(credentials: &SteamCredentials) -> CredentialCheck {
    let key = js_trim(&credentials.api_key);
    let id = js_trim(&credentials.steam_id64);
    if !id.is_empty() && !STEAM_ID64.is_match(id) {
        return invalid(t_main("mainScrapers.steam.badId", None));
    }
    if key.is_empty() {
        return unchecked(t_main("mainScrapers.steam.enterKey", None));
    }
    let url = match build_url(
        &format!("{STEAM_WEB_API}/ISteamUser/GetPlayerSummaries/v2/"),
        &[
            ("key", key.into()),
            (
                "steamids",
                if id.is_empty() { STEAM_PROBE_ID64 } else { id }.into(),
            ),
        ],
    ) {
        Ok(url) => url,
        Err(_) => return cannot_check(CredentialService::Steam, &Failure::Unexpected),
    };
    let players: Vec<Value> = match get_json(&url, RequestInit::default()).await {
        Ok(body) => {
            let players = body
                .get("response")
                .and_then(|response| response.get("players"))
                .and_then(Value::as_array);
            match players {
                Some(players) => players.clone(),
                None => {
                    return cannot_check(
                        CredentialService::Steam,
                        &Failure::check("mainScrapers.check.unexpectedResponse"),
                    )
                }
            }
        }
        Err(err) => {
            // Steam's own refusal is a short HTML page ("Access is denied. ... verify your key= parameter"): 403
            // here, 401 on other interfaces.
            if let Some(http) = err.downcast_ref::<HttpError>() {
                let status = http.status as i64;
                if (status == 401 || status == 403)
                    && STEAM_DENIED.is_match(http.body.as_deref().unwrap_or(""))
                {
                    return invalid(t_main("mainScrapers.steam.rejected", None));
                }
            }
            return cannot_check(CredentialService::Steam, &Failure::of(err));
        }
    };
    if id.is_empty() {
        return valid(t_main("mainScrapers.steam.enterId", None));
    }
    let mut player: Option<&Value> = None;
    for p in &players {
        // `p.steamid` of a null entry threw in TS: the outer catch's "unexpected error".
        if p.is_null() {
            return cannot_check(CredentialService::Steam, &Failure::Unexpected);
        }
        if p.get("steamid").and_then(Value::as_str) == Some(id) {
            player = Some(p);
            break;
        }
    }
    let Some(player) = player else {
        return invalid(t_main("mainScrapers.steam.noAccount", None));
    };
    let persona = match player.get("personaname") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(utf16_prefix(js_trim(name), 40)),
        // `.trim()` of a value that is no text threw in TS.
        Some(_) => return cannot_check(CredentialService::Steam, &Failure::Unexpected),
    };
    valid(match persona.filter(|p| !p.is_empty()) {
        Some(persona) => t_main(
            "mainScrapers.steam.bothWorkPersona",
            Some(&translate_vars! { "persona" => persona }),
        ),
        None => t_main("mainScrapers.steam.bothWork", None),
    })
}

async fn check_retro_achievements(credentials: &RetroachievementsCredentials) -> CredentialCheck {
    let user = js_trim(&credentials.username);
    let key = js_trim(&credentials.api_key);
    if user.is_empty() || key.is_empty() {
        return unchecked(t_main("mainScrapers.ra.enterBoth", None));
    }
    let answer = ra_profile(
        &RaCredentials {
            username: user.to_string(),
            api_key: key.to_string(),
        },
        CallOptions {
            direct: Some(true),
            http: Some(request()),
        },
    )
    .await;
    match answer {
        Ok(None) => invalid(t_main(
            "mainScrapers.ra.noUser",
            Some(&translate_vars! { "user" => utf16_prefix(user, 40) }),
        )),
        Ok(Some(profile)) => valid(t_main(
            "mainScrapers.ra.signedIn",
            Some(&translate_vars! { "user" => utf16_prefix(&profile.user, 40) }),
        )),
        Err(err) => {
            if err.downcast_ref::<RaAuthError>().is_some() {
                return invalid(t_main("mainScrapers.ra.rejected", None));
            }
            cannot_check(CredentialService::Retroachievements, &Failure::of(err))
        }
    }
}
