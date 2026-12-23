// IGDB API v4 (docs/research/metadata-apis.md section 2): Twitch client-credentials token, Apicalypse queries.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, GameMetadata, GameMetadataLinks, MetadataCandidate, ScraperId, Settings,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::hltb::normalize_title;
use super::http::{
    http_json, service_error, HttpError, HttpErrorInfo, HttpOptions, Limiter, RateLimiter,
    RequestInit,
};
use super::igdb_login::{create_igdb_login, IgdbLogin, IGDB_LOGIN};
use super::platform_ids::{
    platform_id_for, platform_key_for_game, search_name_for, PlatformScraper,
};
use super::types::{ScrapedMedia, ScrapedResult, Scraper, ScraperRecord};
use crate::i18n::t_main;
use crate::logger::{create_logger, Logger};
use crate::util::text::{is_js_whitespace, js_trim};

pub const IGDB_BASE_URL: &str = "https://api.igdb.com/v4";
pub const TWITCH_TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
pub const IGDB_IMAGE_BASE_URL: &str = "https://images.igdb.com/igdb/image/upload";
const SERVICE: &str = "IGDB";
const MAX_CANDIDATES: usize = 15;
const MAX_SCREENSHOTS: usize = 6;
/// Refresh the token this long before Twitch says it expires.
const TOKEN_SAFETY_MS: f64 = 60_000.0;
/// Main game, remake, remaster, expanded game, port: listed before DLC, bundles and mods.
const PRIMARY_GAME_TYPES: [i64; 5] = [0, 8, 9, 10, 11];
/// IGDB's largest page: ids asked about in one `records_of` request.
const MAX_IDS_PER_QUERY: usize = 500;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct TwitchToken {
    access_token: Option<String>,
    expires_in: Option<f64>,
}

/// A record of which only the id and the name are read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Named {
    pub id: Option<i64>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IgdbImage {
    pub id: Option<i64>,
    pub image_id: Option<String>,
    pub width: Option<f64>,
    pub height: Option<f64>,
}

impl IgdbImage {
    fn image_id(&self) -> Option<&str> {
        self.image_id.as_deref().filter(|id| !id.is_empty())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct IgdbGameSummary {
    id: i64,
    name: Option<String>,
    first_release_date: Option<f64>,
    platforms: Option<Vec<Named>>,
    cover: Option<IgdbImage>,
    game_type: Option<i64>,
    version_title: Option<String>,
    /// The game this record is an edition of ("Limited Edition", "Game of the Year Edition"): its id.
    version_parent: Option<i64>,
    alternative_names: Option<Vec<Named>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IgdbMultiplayerMode {
    pub offlinemax: Option<i64>,
    pub onlinemax: Option<i64>,
    pub offlinecoopmax: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IgdbInvolvedCompany {
    pub company: Option<Named>,
    pub developer: Option<bool>,
    pub publisher: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IgdbReleaseDate {
    pub date: Option<f64>,
}

/// A full IGDB game record: the fields of `GAME_FIELDS` the port reads.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IgdbGame {
    pub id: i64,
    pub name: Option<String>,
    pub first_release_date: Option<f64>,
    pub cover: Option<IgdbImage>,
    pub summary: Option<String>,
    pub storyline: Option<String>,
    pub total_rating: Option<f64>,
    pub aggregated_rating: Option<f64>,
    pub rating: Option<f64>,
    pub url: Option<String>,
    pub genres: Option<Vec<Named>>,
    pub themes: Option<Vec<Named>>,
    pub game_modes: Option<Vec<Named>>,
    pub player_perspectives: Option<Vec<Named>>,
    pub multiplayer_modes: Option<Vec<IgdbMultiplayerMode>>,
    pub artworks: Option<Vec<IgdbImage>>,
    pub screenshots: Option<Vec<IgdbImage>>,
    pub involved_companies: Option<Vec<IgdbInvolvedCompany>>,
    pub release_dates: Option<Vec<IgdbReleaseDate>>,
}

/// A record of the logos endpoint.
pub type IgdbLogo = IgdbImage;

const SEARCH_FIELDS: &str = "name,slug,first_release_date,platforms.name,cover.image_id,game_type,version_title,version_parent,alternative_names.name";

const GAME_FIELDS: &str = concat!(
    "name,slug,summary,storyline,first_release_date,total_rating,aggregated_rating,rating,url,game_type,",
    "genres.name,themes.name,game_modes.name,player_perspectives.name,",
    "multiplayer_modes.offlinemax,multiplayer_modes.onlinemax,multiplayer_modes.offlinecoopmax,",
    "cover.image_id,cover.width,cover.height,artworks.image_id,artworks.width,artworks.height,screenshots.image_id,",
    "involved_companies.company.name,involved_companies.developer,involved_companies.publisher,",
    "release_dates.date,platforms.name"
);

#[derive(Clone, Default)]
pub struct IgdbOptions {
    pub base_url: Option<String>,
    pub token_url: Option<String>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub log: Option<Logger>,
    /// The refusal memory (igdb_login.rs); the app's scraper shares `IGDB_LOGIN`, a test gets its own.
    pub login: Option<IgdbLogin>,
}

/// Twitch refused the IGDB credentials (now, earlier in this run, or in the last one): returned without a request
/// until they change or Settings' check says they work. An HttpError with status 403, so callers that treat a refusal
/// as "wait for new credentials" (review_scores.rs) keep doing so.
///
/// PORT-NOTE: the TS class extended HttpError. This type is deliberately no `std::error::Error`: its own conversion
/// into `anyhow::Error` (`.into()` or `?`) makes an error that answers `downcast_ref` for both this type and
/// `HttpError`, which is what `instanceof` did.
#[derive(Debug, Clone, PartialEq)]
pub struct IgdbLoginRejectedError {
    pub http: HttpError,
}

impl IgdbLoginRejectedError {
    pub fn new(url: &str, body: Option<String>) -> Self {
        IgdbLoginRejectedError {
            http: HttpError::new(
                format!(
                    "{SERVICE}: {}",
                    t_main("mainScrapers.igdb.loginRejected", None)
                ),
                HttpErrorInfo {
                    status: 403,
                    url: url.to_string(),
                    body,
                    ..Default::default()
                },
            ),
        }
    }
}

impl std::fmt::Display for IgdbLoginRejectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.http.fmt(f)
    }
}

impl From<IgdbLoginRejectedError> for anyhow::Error {
    fn from(err: IgdbLoginRejectedError) -> Self {
        anyhow::Error::new(err.http.clone()).context(err)
    }
}

/// Whether an error is an IgdbLoginRejectedError (the refused login, not the one game it was for).
pub fn is_igdb_login_rejected(err: &anyhow::Error) -> bool {
    err.downcast_ref::<IgdbLoginRejectedError>().is_some()
}

/// Twitch's own refusal of the credentials: 400 "invalid client", 401, 403 "invalid client secret", as JSON.
fn is_twitch_refusal(err: &HttpError) -> bool {
    if !matches!(err.status, 400 | 401 | 403) {
        return false;
    }
    serde_json::from_str::<serde_json::Value>(err.body.as_deref().unwrap_or(""))
        .is_ok_and(|body| body.get("message").is_some_and(|m| m.is_string()))
}

/// The one IGDB token bucket of the app (4 req / s): the scraper and `direct_art/igdb_external.rs` share it, so the
/// full lane's text queries and the cover lane's external-id lookups never add up to twice the allowed rate.
pub static IGDB_LIMITER: LazyLock<Arc<RateLimiter>> =
    LazyLock::new(|| Arc::new(RateLimiter::new(4.0, 1.0)));

/// Build an IGDB image URL for an image id and size token (t_cover_big_2x, t_1080p, ...). `ext`: 'jpg' (the default)
/// or 'png'.
pub fn igdb_image_url(image_id: &str, size: &str, ext: Option<&str>) -> String {
    format!(
        "{IGDB_IMAGE_BASE_URL}/{size}/{image_id}.{}",
        ext.unwrap_or("jpg")
    )
}

/// Escape a free-text term for an Apicalypse string literal.
pub fn apicalypse_string(term: &str) -> String {
    // Control characters, backslashes and quotes become spaces, then every run of white space one space.
    term.split(|c: char| (c as u32) < 32 || c == '\\' || c == '"' || is_js_whitespace(c))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn unix_to_iso_date(seconds: Option<f64>) -> Option<String> {
    let seconds = seconds.filter(|s| *s != 0.0 && s.is_finite())?;
    // PORT-NOTE: a date outside the calendar's range made `toISOString` throw; it is no date here.
    Utc.timestamp_millis_opt((seconds * 1000.0) as i64)
        .single()
        .map(|at| at.format("%Y-%m-%d").to_string())
}

fn names(list: Option<&[Named]>) -> Vec<String> {
    list.unwrap_or(&[])
        .iter()
        .filter_map(|n| n.name.as_deref())
        .map(js_trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

fn players_of(game: &IgdbGame) -> Option<String> {
    let local = game
        .multiplayer_modes
        .iter()
        .flatten()
        .map(|m| m.offlinemax.unwrap_or(0).max(m.offlinecoopmax.unwrap_or(0)))
        .fold(0, i64::max);
    if local > 1 {
        return Some(format!("1-{local}"));
    }
    let modes = names(game.game_modes.as_deref());
    if !modes.is_empty() && modes.iter().all(|m| m.to_lowercase() == "single player") {
        return Some("1".to_string());
    }
    None
}

fn release_date_of(game: &IgdbGame) -> Option<String> {
    if let Some(first) = unix_to_iso_date(game.first_release_date) {
        return Some(first);
    }
    let earliest = game
        .release_dates
        .iter()
        .flatten()
        .filter_map(|r| r.date)
        .filter(|d| *d > 0.0)
        .reduce(f64::min);
    unix_to_iso_date(earliest)
}

fn rating_of(game: &IgdbGame) -> Option<f64> {
    let value = game
        .total_rating
        .or(game.aggregated_rating)
        .or(game.rating)
        .filter(|v| v.is_finite())?;
    // Math.round
    Some((value + 0.5).floor().clamp(0.0, 100.0))
}

fn non_empty<T>(list: Vec<T>) -> Option<Vec<T>> {
    (!list.is_empty()).then_some(list)
}

/// Map a full IGDB game record to PlayOut metadata and media URLs.
pub fn map_igdb_game(game: &IgdbGame, logo: Option<&IgdbLogo>) -> ScrapedResult {
    let mut developers: Vec<String> = Vec::new();
    let mut publishers: Vec<String> = Vec::new();
    for ic in game.involved_companies.iter().flatten() {
        let name = ic
            .company
            .as_ref()
            .and_then(|c| c.name.as_deref())
            .map(js_trim)
            .filter(|n| !n.is_empty());
        let Some(name) = name.map(str::to_string) else {
            continue;
        };
        if ic.developer == Some(true) && !developers.contains(&name) {
            developers.push(name.clone());
        }
        if ic.publisher == Some(true) && !publishers.contains(&name) {
            publishers.push(name);
        }
    }
    let text = |value: &Option<String>| {
        value
            .as_deref()
            .map(js_trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    let tags: IndexSet<String> = [&game.themes, &game.game_modes, &game.player_perspectives]
        .into_iter()
        .flat_map(|list| names(list.as_deref()))
        .collect();
    let metadata = GameMetadata {
        sources: Some(IndexMap::from([("igdb".to_string(), game.id.to_string())])),
        description: text(&game.summary).or_else(|| text(&game.storyline)),
        release_date: release_date_of(game),
        developers: non_empty(developers),
        publishers: non_empty(publishers),
        genres: non_empty(names(game.genres.as_deref())),
        tags: non_empty(tags.into_iter().collect()),
        rating: rating_of(game),
        players: players_of(game),
        links: game
            .url
            .clone()
            .filter(|url| !url.is_empty())
            .map(|url| GameMetadataLinks {
                website: Some(url),
                ..Default::default()
            }),
        ..Default::default()
    };

    let with_image = |list: &Option<Vec<IgdbImage>>| -> Vec<IgdbImage> {
        list.iter()
            .flatten()
            .filter(|image| image.image_id().is_some())
            .cloned()
            .collect()
    };
    let artworks = with_image(&game.artworks);
    let screenshots = with_image(&game.screenshots);
    // Prefer a landscape artwork for the hero; fall back to the first screenshot.
    let hero = artworks
        .iter()
        .find(|a| a.width.unwrap_or(0.0) >= a.height.unwrap_or(0.0))
        .or_else(|| artworks.first())
        .or_else(|| screenshots.first());
    let url_of = |image: Option<&IgdbImage>, size: &str, ext: Option<&str>| {
        image
            .and_then(IgdbImage::image_id)
            .map(|id| igdb_image_url(id, size, ext))
    };
    let media = ScrapedMedia {
        cover: url_of(game.cover.as_ref(), "t_cover_big_2x", None),
        hero: url_of(hero, "t_1080p", None),
        screenshots: non_empty(
            screenshots
                .iter()
                .take(MAX_SCREENSHOTS)
                .filter_map(|s| url_of(Some(s), "t_screenshot_huge", None))
                .collect(),
        ),
        logo: url_of(logo, "t_1080p", Some("png")),
        ..Default::default()
    };
    ScrapedResult {
        title: game.name.clone(),
        metadata,
        media,
    }
}

fn describe(err: &HttpError) -> Option<String> {
    match err.status {
        401 => Some("invalid client id or secret".to_string()),
        403 => Some("access denied; check the Twitch application".to_string()),
        400 => Some(match err.body.as_deref().filter(|b| !b.is_empty()) {
            Some(body) => {
                // `body.slice(0, 160)`: UTF-16 units.
                let units: Vec<u16> = body.encode_utf16().take(160).collect();
                format!("bad request ({})", String::from_utf16_lossy(&units))
            }
            None => "bad request".to_string(),
        }),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Credentials {
    client_id: String,
    client_secret: String,
}

impl Credentials {
    fn is_complete(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }
}

struct CachedToken {
    credentials: Credentials,
    token: String,
    /// ms since the epoch.
    expires_at: f64,
}

/// A failed token request, in a form every caller that waited for it can have.
#[derive(Clone)]
enum TokenError {
    Rejected(IgdbLoginRejectedError),
    Http(HttpError),
    Other(String),
}

impl From<TokenError> for anyhow::Error {
    fn from(err: TokenError) -> Self {
        match err {
            TokenError::Rejected(err) => err.into(),
            TokenError::Http(err) => err.into(),
            TokenError::Other(message) => anyhow::anyhow!(message),
        }
    }
}

type TokenFuture = Shared<BoxFuture<'static, Result<String, TokenError>>>;

struct TokenRequest {
    /// Tells this request from a later one (TS: `tokenRequest === entry`).
    serial: u64,
    credentials: Credentials,
    promise: TokenFuture,
}

#[derive(Default)]
struct State {
    cached: Option<CachedToken>,
    token_request: Option<TokenRequest>,
    next_serial: u64,
    /// The credentials last asked about: what `available()` (which gets no settings) answers for.
    last_seen: Option<Credentials>,
}

struct Inner {
    base_url: String,
    token_url: String,
    limiter: Arc<RateLimiter>,
    log: Logger,
    login: IgdbLogin,
    state: Mutex<State>,
    /// Set after the logos endpoint answers 4xx so later fetches skip it.
    logos_unsupported: AtomicBool,
}

/// Forgets a token request when it ends, however it ends (TS: `finally`).
struct TokenRequestEnd {
    inner: Arc<Inner>,
    serial: u64,
}

impl Drop for TokenRequestEnd {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock();
        if state
            .token_request
            .as_ref()
            .is_some_and(|request| request.serial == self.serial)
        {
            state.token_request = None;
        }
    }
}

/// The IGDB scraper plus its Twitch token, shared with `direct_art/igdb_external.rs` (one token request per app).
#[derive(Clone)]
pub struct IgdbScraper {
    inner: Arc<Inner>,
}

/// The record's name with its version ("X (Limited Edition)"), unless the name already ends with it.
fn titled(game: &IgdbGameSummary) -> String {
    let name = game.name.clone().unwrap_or_default();
    let version = js_trim(game.version_title.as_deref().unwrap_or(""));
    if version.is_empty() {
        return name;
    }
    let said = normalize_title(version);
    if !said.is_empty() && normalize_title(&name).ends_with(&said) {
        name
    } else {
        format!("{name} ({version})")
    }
}

fn to_candidate(game: &IgdbGameSummary) -> MetadataCandidate {
    let platforms = names(game.platforms.as_deref());
    MetadataCandidate {
        scraper: ScraperId::Igdb,
        external_id: game.id.to_string(),
        title: titled(game),
        by_id: None,
        alt_titles: non_empty(names(game.alternative_names.as_deref())),
        release_date: unix_to_iso_date(game.first_release_date),
        platform: (!platforms.is_empty()).then(|| platforms[..platforms.len().min(3)].join(", ")),
        platform_ids: non_empty(
            game.platforms
                .iter()
                .flatten()
                .filter_map(|p| p.id)
                .collect(),
        ),
        cover: game
            .cover
            .as_ref()
            .and_then(IgdbImage::image_id)
            .map(|id| igdb_image_url(id, "t_cover_big", None)),
    }
}

/// `/^\d+$/`
fn is_numeric(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

fn now_ms() -> f64 {
    Utc::now().timestamp_millis() as f64
}

impl Inner {
    fn credentials(&self, settings: &Settings) -> Credentials {
        let igdb = &settings.scrapers.igdb;
        let credentials = Credentials {
            client_id: js_trim(&igdb.client_id).to_string(),
            client_secret: js_trim(&igdb.client_secret).to_string(),
        };
        self.state.lock().last_seen = Some(credentials.clone());
        credentials
    }

    async fn request_token(&self, credentials: &Credentials) -> Result<String, TokenError> {
        let Credentials {
            client_id,
            client_secret,
        } = credentials;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", client_id)
            .append_pair("client_secret", client_secret)
            .append_pair("grant_type", "client_credentials")
            .finish();
        let answer = http_json::<TwitchToken>(
            &self.token_url,
            RequestInit {
                method: Some("POST".to_string()),
                headers: IndexMap::from([(
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                )]),
                body: Some(body.into_bytes()),
                ..Default::default()
            },
            HttpOptions {
                log: Some(self.log.clone()),
                ..Default::default()
            },
        )
        .await;
        let token = match answer {
            Ok(token) => token,
            Err(err) => {
                let Some(http) = err.downcast_ref::<HttpError>() else {
                    return Err(TokenError::Other(err.to_string()));
                };
                if is_twitch_refusal(http) {
                    // Said once per credentials: every later request with them fails at once, without a request or a
                    // log line.
                    if self.login.reject(client_id, client_secret) {
                        self.log.warn(format!(
                            "Twitch rejected the IGDB client ID / client secret (HTTP {}); IGDB is not asked again until they change in Settings > Metadata",
                            http.status
                        ));
                    }
                    return Err(TokenError::Rejected(IgdbLoginRejectedError::new(
                        &self.token_url,
                        http.body.clone(),
                    )));
                }
                return Err(TokenError::Http(service_error(
                    SERVICE,
                    http,
                    Some(&|e: &HttpError| {
                        matches!(e.status, 400 | 401 | 403)
                            .then(|| "invalid client id or secret".to_string())
                    }),
                )));
            }
        };
        let Some(access_token) = token.access_token.filter(|t| !t.is_empty()) else {
            return Err(TokenError::Http(HttpError::new(
                format!("{SERVICE}: token response without access_token"),
                HttpErrorInfo {
                    status: 200,
                    url: self.token_url.clone(),
                    ..Default::default()
                },
            )));
        };
        let ttl_ms = (token.expires_in.unwrap_or(0.0) * 1000.0 - TOKEN_SAFETY_MS).max(0.0);
        self.state.lock().cached = Some(CachedToken {
            credentials: credentials.clone(),
            token: access_token.clone(),
            expires_at: now_ms() + ttl_ms,
        });
        if self.login.accept(client_id, client_secret) {
            self.log.info("IGDB accepted the client ID / client secret");
        }
        self.log.debug(format!(
            "IGDB token obtained, valid for {} h",
            (ttl_ms / 3_600_000.0).round()
        ));
        Ok(access_token)
    }

    async fn get_token(
        self: &Arc<Self>,
        settings: &Settings,
        force: bool,
    ) -> anyhow::Result<String> {
        let credentials = self.credentials(settings);
        if !credentials.is_complete() {
            return Err(HttpError::new(
                format!("{SERVICE}: client id and secret not configured"),
                HttpErrorInfo {
                    status: 401,
                    url: self.token_url.clone(),
                    ..Default::default()
                },
            )
            .into());
        }
        if self
            .login
            .is_rejected(&credentials.client_id, &credentials.client_secret)
        {
            return Err(IgdbLoginRejectedError::new(&self.token_url, None).into());
        }
        let promise = {
            let mut state = self.state.lock();
            if let Some(cached) = state.cached.as_ref().filter(|cached| {
                !force && cached.credentials == credentials && now_ms() < cached.expires_at
            }) {
                return Ok(cached.token.clone());
            }
            // A request in flight is shared only by callers with the same credentials: a refusal of the old
            // ones must never reach a caller that already has new ones.
            match state
                .token_request
                .as_ref()
                .filter(|request| request.credentials == credentials)
            {
                Some(request) => request.promise.clone(),
                None => {
                    state.next_serial += 1;
                    let serial = state.next_serial;
                    let inner = self.clone();
                    let asked = credentials.clone();
                    // Its own task: like a promise, it goes on when the caller that started it goes away.
                    let task = crate::main_process::spawn_awaited(async move {
                        // Made in here, not captured: a runtime that shuts down drops the task inside `spawn`, and
                        // the guard's drop would then wait for the state lock held around it.
                        let end = TokenRequestEnd { inner, serial };
                        end.inner.request_token(&asked).await
                    });
                    let promise: TokenFuture = async move {
                        task.await
                            .unwrap_or_else(|err| Err(TokenError::Other(err.to_string())))
                    }
                    .boxed()
                    .shared();
                    state.token_request = Some(TokenRequest {
                        serial,
                        credentials,
                        promise: promise.clone(),
                    });
                    promise
                }
            }
        };
        Ok(promise.await?)
    }

    async fn send<T: DeserializeOwned + 'static>(
        &self,
        url: &str,
        client_id: &str,
        token: &str,
        body: &str,
    ) -> anyhow::Result<T> {
        http_json::<T>(
            url,
            RequestInit {
                method: Some("POST".to_string()),
                headers: IndexMap::from([
                    ("Client-ID".to_string(), client_id.to_string()),
                    ("Authorization".to_string(), format!("Bearer {token}")),
                    ("Accept".to_string(), "application/json".to_string()),
                    ("Content-Type".to_string(), "text/plain".to_string()),
                ]),
                body: Some(body.as_bytes().to_vec()),
                ..Default::default()
            },
            HttpOptions {
                limiter: Some(self.limiter.clone() as Arc<dyn Limiter>),
                log: Some(self.log.clone()),
                ..Default::default()
            },
        )
        .await
    }

    async fn query<T: DeserializeOwned + 'static>(
        self: &Arc<Self>,
        settings: &Settings,
        endpoint: &str,
        body: &str,
    ) -> anyhow::Result<T> {
        let url = format!("{}/{endpoint}", self.base_url);
        let client_id = self.credentials(settings).client_id;
        let attempt = |force: bool| {
            let (url, client_id) = (&url, &client_id);
            async move {
                let token = self.get_token(settings, force).await?;
                self.send::<T>(url, client_id, &token, body).await
            }
        };
        let mut result = attempt(false).await;
        // An expired or revoked token answers 401: get a fresh one and try once more.
        if result.as_ref().err().and_then(status_of) == Some(401) {
            self.log.debug("IGDB answered 401; refreshing the token");
            result = attempt(true).await;
        }
        result.map_err(|err| {
            // Token errors are already labelled by request_token; only API responses need the generic mapping.
            match err.downcast_ref::<HttpError>() {
                Some(http) if !http.message.starts_with(&format!("{SERVICE}: ")) => {
                    service_error(SERVICE, http, Some(&describe)).into()
                }
                _ => err,
            }
        })
    }

    async fn fetch_logo(self: &Arc<Self>, settings: &Settings, game_id: &str) -> Option<IgdbLogo> {
        if self.logos_unsupported.load(Ordering::SeqCst) {
            return None;
        }
        let logos = self
            .query::<Vec<IgdbLogo>>(
                settings,
                "logos",
                &format!("fields image_id,width,height; where game = {game_id}; limit 1;"),
            )
            .await;
        match logos {
            Ok(logos) => logos.into_iter().next(),
            Err(err) => {
                match status_of(&err).filter(|s| (400..500).contains(s) && *s != 429) {
                    Some(status) => {
                        self.logos_unsupported.store(true, Ordering::SeqCst);
                        self.log.info(format!(
                            "IGDB logos endpoint unavailable (HTTP {status}); logos will come from other scrapers"
                        ));
                    }
                    None => self
                        .log
                        .warn(format!("IGDB logo lookup failed for game {game_id}: {err}")),
                }
                None
            }
        }
    }
}

/// The status of an HttpError; `None` for any other error.
fn status_of(err: &anyhow::Error) -> Option<u16> {
    err.downcast_ref::<HttpError>().map(|http| http.status)
}

pub fn create_igdb_scraper(options: IgdbOptions) -> IgdbScraper {
    IgdbScraper {
        inner: Arc::new(Inner {
            base_url: options
                .base_url
                .as_deref()
                .unwrap_or(IGDB_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            token_url: options
                .token_url
                .unwrap_or_else(|| TWITCH_TOKEN_URL.to_string()),
            limiter: options
                .limiter
                .unwrap_or_else(|| Arc::new(RateLimiter::new(4.0, 1.0))),
            log: options
                .log
                .unwrap_or_else(|| create_logger("scrapers:igdb")),
            login: options.login.unwrap_or_else(|| create_igdb_login(None)),
            state: Mutex::new(State::default()),
            logos_unsupported: AtomicBool::new(false),
        }),
    }
}

impl IgdbScraper {
    pub async fn token(&self, settings: &Settings) -> anyhow::Result<String> {
        self.inner.get_token(settings, false).await
    }

    /// Whether Twitch refused the credentials of `settings` (no request is made with them until they change).
    pub fn login_rejected(&self, settings: &Settings) -> bool {
        let credentials = self.inner.credentials(settings);
        self.inner
            .login
            .is_rejected(&credentials.client_id, &credentials.client_secret)
    }

    /// One Apicalypse query to an IGDB endpoint, with the scraper's token, limiter and 401 retry (review_scores.rs).
    pub async fn query<T: DeserializeOwned + 'static>(
        &self,
        settings: &Settings,
        endpoint: &str,
        body: &str,
    ) -> anyhow::Result<T> {
        self.inner.query(settings, endpoint, body).await
    }

    /// `titleOf`: the record's name, then its alternative names.
    async fn titles(
        &self,
        external_id: &str,
        settings: &Settings,
    ) -> anyhow::Result<Option<Vec<String>>> {
        if !is_numeric(external_id) {
            return Ok(None);
        }
        let games: Vec<IgdbGameSummary> = self
            .query(
                settings,
                "games",
                &format!("fields name,alternative_names.name; where id = {external_id}; limit 1;"),
            )
            .await?;
        Ok(games.into_iter().next().and_then(|game| {
            let name = game.name.filter(|name| !name.is_empty())?;
            let mut titles = vec![name];
            titles.extend(names(game.alternative_names.as_deref()));
            Some(titles)
        }))
    }

    /// `recordsOf`.
    async fn records(
        &self,
        external_ids: &[String],
        settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ScraperRecord>> {
        let mut out = IndexMap::new();
        let ids: IndexSet<&str> = external_ids
            .iter()
            .map(String::as_str)
            .filter(|id| is_numeric(id))
            .collect();
        let ids: Vec<&str> = ids.into_iter().collect();
        for batch in ids.chunks(MAX_IDS_PER_QUERY) {
            let games: Vec<IgdbGameSummary> = self
                .query(
                    settings,
                    "games",
                    &format!(
                        "fields name,version_title; where id = ({}); limit {MAX_IDS_PER_QUERY};",
                        batch.join(",")
                    ),
                )
                .await?;
            for game in &games {
                if game.name.as_deref().unwrap_or("").is_empty() {
                    continue;
                }
                out.insert(
                    game.id.to_string(),
                    ScraperRecord {
                        title: titled(game),
                    },
                );
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl Scraper for IgdbScraper {
    fn id(&self) -> ScraperId {
        ScraperId::Igdb
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        self.inner.credentials(settings).is_complete()
    }

    /// Left out of the metadata chains while Twitch refuses the credentials last seen: no per-game errors meanwhile.
    fn available(&self) -> bool {
        let last_seen = self.inner.state.lock().last_seen.clone();
        last_seen.is_none_or(|seen| {
            !self
                .inner
                .login
                .is_rejected(&seen.client_id, &seen.client_secret)
        })
    }

    async fn title_of(
        &self,
        external_id: &str,
        settings: &Settings,
    ) -> Option<anyhow::Result<Option<Vec<String>>>> {
        Some(self.titles(external_id, settings).await)
    }

    async fn records_of(
        &self,
        external_ids: &[String],
        settings: &Settings,
    ) -> Option<anyhow::Result<IndexMap<String, ScraperRecord>>> {
        Some(self.records(external_ids, settings).await)
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let term = apicalypse_string(&search_name_for(game, query));
        if term.is_empty() {
            return Ok(Vec::new());
        }
        let platform = platform_id_for(PlatformScraper::Igdb, &platform_key_for_game(game))
            .map(|id| format!(" where platforms = ({id});"))
            .unwrap_or_default();
        let body =
            format!("fields {SEARCH_FIELDS}; search \"{term}\";{platform} limit {MAX_CANDIDATES};");
        let games: Vec<IgdbGameSummary> = self.query(settings, "games", &body).await?;
        // A game's own record before the records of its editions (IGDB lists "X - Limited Edition" as a main game whose
        // `version_parent` is X) and before DLC, bundles and mods: they stay findable, behind it.
        let (primary, secondary): (Vec<_>, Vec<_>) = games.iter().partition(|g| {
            g.version_parent.unwrap_or(0) == 0
                && g.game_type.is_none_or(|t| PRIMARY_GAME_TYPES.contains(&t))
        });
        Ok(primary
            .into_iter()
            .chain(secondary)
            .map(to_candidate)
            .collect())
    }

    async fn fetch(
        &self,
        _game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        _kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let id = candidate.external_id.as_str();
        if !is_numeric(id) {
            anyhow::bail!("{SERVICE}: invalid game id {id}");
        }
        let games: Vec<IgdbGame> = self
            .query(
                settings,
                "games",
                &format!("fields {GAME_FIELDS}; where id = {id}; limit 1;"),
            )
            .await?;
        let Some(game) = games.into_iter().next() else {
            return Err(HttpError::new(
                format!("{SERVICE}: game {id} not found"),
                HttpErrorInfo {
                    status: 404,
                    url: format!("{}/games", self.inner.base_url),
                    ..Default::default()
                },
            )
            .into());
        };
        let logo = self.inner.fetch_logo(settings, id).await;
        Ok(map_igdb_game(&game, logo.as_ref()))
    }
}

/// The app's IGDB scraper.
pub static IGDB_SCRAPER: LazyLock<Arc<IgdbScraper>> = LazyLock::new(|| {
    Arc::new(create_igdb_scraper(IgdbOptions {
        limiter: Some(IGDB_LIMITER.clone()),
        login: Some(IGDB_LOGIN.clone()),
        ..Default::default()
    }))
});
