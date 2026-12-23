// TheGamesDB API v1 (docs/research/metadata-apis.md section 4): monthly allowance, so every record is cached.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use indexmap::{IndexMap, IndexSet};
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, GameMetadata, MetadataCandidate, ScraperId, Settings};
use serde_json::Value;

use super::http::{
    build_url, http_json, service_error, HttpError, HttpErrorInfo, HttpOptions, QueryValue,
    RateLimiter,
};
use super::platform_ids::{
    platform_id_for, platform_key_for_game, search_name_for, PlatformScraper,
};
use super::types::{ScrapedMedia, ScrapedResult, Scraper};
use crate::logger::{create_logger, Logger};
use crate::util::text::js_trim;

pub const TGDB_BASE_URL: &str = "https://api.thegamesdb.net";
const SERVICE: &str = "TheGamesDB";
const MAX_CANDIDATES: usize = 15;
const MAX_SCREENSHOTS: usize = 6;
const CACHE_SIZE: usize = 200;
/// Genre / developer / publisher tables change rarely; one call each per day at most.
const TABLE_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const GAME_FIELDS: &str =
    "players,publishers,genres,overview,last_updated,rating,platform,coop,youtube";
const IMAGE_TYPES: &str = "boxart,fanart,clearlogo,screenshot,titlescreen";
/// After an HTTP 429 (the key's allowance is used up) TheGamesDB is not asked again for this long: every further
/// request would be refused too, and each would cost a game a scraper error.
pub const TGDB_RATE_LIMIT_PAUSE_MS: i64 = 60 * 60 * 1000;
/// The statuses a TheGamesDB request is retried on: not 429 (see [`TGDB_RATE_LIMIT_PAUSE_MS`]).
const TGDB_RETRY_STATUSES: [u16; 4] = [500, 502, 503, 504];

/// A non-empty string field.
fn text(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)?
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A whole number of a JSON value.
fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
            .map(|f| f as i64)
    })
}

/// The numeric ids of a list field (`null` or absent: none).
fn ids(value: &Value, field: &str) -> Vec<i64> {
    value
        .get(field)
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(whole).collect())
        .unwrap_or_default()
}

/// A game record, as far as it is read.
#[derive(Debug, Clone)]
struct TgdbGame {
    id: i64,
    game_title: String,
    release_date: Option<String>,
    platform: Option<i64>,
    /// `String(players).trim()`.
    players: Option<String>,
    overview: Option<String>,
    rating: Option<String>,
    coop: Option<String>,
    developers: Vec<i64>,
    genres: Vec<i64>,
    publishers: Vec<i64>,
}

impl TgdbGame {
    /// None without a numeric id or a title.
    fn from_json(value: &Value) -> Option<TgdbGame> {
        Some(TgdbGame {
            id: whole(value.get("id")?)?,
            game_title: text(value, "game_title")?,
            release_date: text(value, "release_date"),
            platform: value.get("platform").and_then(whole),
            players: match value.get("players") {
                Some(Value::String(players)) => Some(js_trim(players).to_string()),
                Some(players @ Value::Number(number)) => {
                    Some(whole(players).map_or_else(|| number.to_string(), |n| n.to_string()))
                }
                _ => None,
            }
            .filter(|players| !players.is_empty()),
            overview: text(value, "overview"),
            rating: text(value, "rating"),
            coop: text(value, "coop"),
            developers: ids(value, "developers"),
            genres: ids(value, "genres"),
            publishers: ids(value, "publishers"),
        })
    }
}

#[derive(Debug, Clone, Default)]
struct TgdbImage {
    kind: Option<String>,
    side: Option<String>,
    filename: Option<String>,
}

impl TgdbImage {
    fn is(&self, kind: &str) -> bool {
        self.kind.as_deref() == Some(kind)
    }

    fn is_front(&self) -> bool {
        self.is("boxart") && self.side.as_deref() == Some("front")
    }
}

/// The images `images[id]` of an answer (`null`, absent, or PHP's empty `[]` for the whole map: none).
fn images_of(images: Option<&Value>, id: &str) -> Vec<TgdbImage> {
    images
        .and_then(|images| images.get(id))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|image| TgdbImage {
            kind: text(image, "type"),
            side: text(image, "side"),
            filename: text(image, "filename"),
        })
        .collect()
}

/// The CDN roots by size ('original', 'small', 'thumb', 'cropped_center_thumb', 'medium', 'large').
type BaseUrls = HashMap<String, String>;

fn base_urls(value: Option<&Value>) -> Option<BaseUrls> {
    Some(
        value?
            .as_object()?
            .iter()
            .filter_map(|(size, url)| Some((size.clone(), url.as_str()?.to_string())))
            .collect(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TableName {
    Genres,
    Developers,
    Publishers,
}

impl TableName {
    fn as_str(self) -> &'static str {
        match self {
            TableName::Genres => "genres",
            TableName::Developers => "developers",
            TableName::Publishers => "publishers",
        }
    }

    fn path(self) -> &'static str {
        match self {
            TableName::Genres => "/v1/Genres",
            TableName::Developers => "/v1/Developers",
            TableName::Publishers => "/v1/Publishers",
        }
    }
}

#[derive(Debug, Clone)]
struct CachedGame {
    game: TgdbGame,
    boxart: Vec<TgdbImage>,
    boxart_base: Option<BaseUrls>,
    platform_name: Option<String>,
}

/// Retry settings of the API requests (tests: no waits).
#[derive(Debug, Clone, Default)]
pub struct TheGamesDbHttpOptions {
    pub retries: Option<u32>,
    pub delays_ms: Option<Vec<u64>>,
    pub retry_statuses: Option<Vec<u16>>,
}

#[derive(Clone, Default)]
pub struct TheGamesDbOptions {
    pub base_url: Option<String>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub log: Option<Logger>,
    /// The clock (tests): epoch milliseconds.
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Retry settings of the API requests (tests: no waits).
    pub http: Option<TheGamesDbHttpOptions>,
}

/// `size`: 'large' unless given.
fn image_url(
    base: Option<&BaseUrls>,
    filename: Option<&str>,
    size: Option<&str>,
) -> Option<String> {
    let filename = filename.filter(|name| !name.is_empty())?;
    let base = base?;
    let root = base
        .get(size.unwrap_or("large"))
        .or_else(|| base.get("original"))
        .or_else(|| base.get("medium"))
        .filter(|root| !root.is_empty())?;
    Some(format!(
        "{}/{}",
        root.trim_end_matches('/'),
        filename.trim_start_matches('/')
    ))
}

/// The platforms by id: v1 returns the map directly, v1.1 wraps it in `data`.
fn platform_names(include: Option<&Value>) -> Option<&Value> {
    let platform = include?.get("platform")?;
    match platform.get("data") {
        Some(data) if data.is_object() || data.is_array() => Some(data),
        _ => Some(platform),
    }
}

fn describe(err: &HttpError) -> Option<String> {
    match err.status {
        401 | 403 | 418 => Some("invalid API key or monthly allowance exhausted".to_string()),
        406 => Some("invalid request (missing or malformed id)".to_string()),
        404 => Some("not found".to_string()),
        _ => None,
    }
}

fn api_key(settings: &Settings) -> String {
    js_trim(&settings.scrapers.thegamesdb.api_key).to_string()
}

fn status_of(err: &anyhow::Error) -> Option<u16> {
    err.downcast_ref::<HttpError>().map(|http| http.status)
}

fn to_candidate(entry: &CachedGame) -> MetadataCandidate {
    let front = entry
        .boxart
        .iter()
        .find(|b| b.is_front())
        .or_else(|| entry.boxart.iter().find(|b| b.is("boxart")))
        .and_then(|b| b.filename.as_deref());
    let base = entry.boxart_base.as_ref();
    MetadataCandidate {
        scraper: ScraperId::Thegamesdb,
        external_id: entry.game.id.to_string(),
        title: entry.game.game_title.clone(),
        by_id: None,
        alt_titles: None,
        release_date: entry.game.release_date.clone(),
        platform: entry.platform_name.clone(),
        platform_ids: entry.game.platform.map(|platform| vec![platform]),
        cover: image_url(base, front, Some("small"))
            .or_else(|| image_url(base, front, Some("thumb"))),
    }
}

type Names = Arc<HashMap<i64, String>>;

struct Table {
    names: Names,
    loaded_at: i64,
}

struct Inner {
    base_url: String,
    limiter: Arc<RateLimiter>,
    log: Logger,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    http: TheGamesDbHttpOptions,
    /// Until when requests are not sent (an HTTP 429 paused the source); 0 = not paused.
    paused_until: Mutex<i64>,
    cache: Mutex<IndexMap<String, CachedGame>>,
    tables: Mutex<HashMap<TableName, Table>>,
    table_requests: Mutex<HashMap<TableName, Shared<BoxFuture<'static, Names>>>>,
}

impl Inner {
    fn available(&self) -> bool {
        (self.now)() >= *self.paused_until.lock()
    }

    fn paused(&self) -> anyhow::Error {
        let err = HttpError::new(
            "paused",
            HttpErrorInfo {
                status: 429,
                url: self.base_url.clone(),
                ..HttpErrorInfo::default()
            },
        );
        service_error(SERVICE, &err, Some(&describe)).into()
    }

    /// Keep a record as the latest one; the oldest goes when there are too many.
    fn remember(&self, id: &str, entry: CachedGame) {
        let mut cache = self.cache.lock();
        cache.shift_remove(id);
        cache.insert(id.to_string(), entry);
        if cache.len() > CACHE_SIZE {
            cache.shift_remove_index(0);
        }
    }

    async fn get(
        &self,
        key: &str,
        path: &str,
        params: Vec<(&str, QueryValue)>,
    ) -> anyhow::Result<Value> {
        if key.is_empty() {
            return Err(HttpError::new(
                format!("{SERVICE}: API key not configured"),
                HttpErrorInfo {
                    status: 403,
                    url: self.base_url.clone(),
                    ..HttpErrorInfo::default()
                },
            )
            .into());
        }
        if !self.available() {
            return Err(self.paused());
        }
        // The rate limiter's wait comes before the pause check: a request that waited while another one got the 429
        // is not sent.
        self.limiter.take().await;
        if !self.available() {
            return Err(self.paused());
        }
        let mut query: Vec<(&str, QueryValue)> = vec![("apikey", key.into())];
        query.extend(params);
        let url = build_url(&format!("{}{path}", self.base_url), &query)?;
        // A 429 is not retried (the allowance is used up); 5xx answers and network failures are, after the usual
        // back-off.
        let options = HttpOptions {
            retries: self.http.retries,
            delays_ms: self.http.delays_ms.clone(),
            retry_statuses: Some(
                self.http
                    .retry_statuses
                    .clone()
                    .unwrap_or_else(|| TGDB_RETRY_STATUSES.to_vec()),
            ),
            log: Some(self.log.clone()),
            ..HttpOptions::default()
        };
        let body = match http_json::<Value>(&url, None, options).await {
            Ok(body) => body,
            Err(err) => {
                let http = err.downcast::<HttpError>()?;
                if http.status == 429 {
                    // Logged once per pause: the requests in flight that are refused too only extend nothing.
                    if self.available() {
                        self.log.warn(format!(
                            "TheGamesDB answered HTTP 429 (allowance used up); not asking it for {} min",
                            TGDB_RATE_LIMIT_PAUSE_MS / 60_000
                        ));
                    }
                    let until = (self.now)() + TGDB_RATE_LIMIT_PAUSE_MS;
                    let mut paused_until = self.paused_until.lock();
                    *paused_until = (*paused_until).max(until);
                }
                return Err(service_error(SERVICE, &http, Some(&describe)).into());
            }
        };
        if let Some(left @ Value::Number(_)) = body.get("remaining_monthly_allowance") {
            self.log.debug(format!(
                "TheGamesDB allowance: {left} requests left this month"
            ));
        }
        Ok(body)
    }

    async fn load_table(&self, key: &str, name: TableName) -> anyhow::Result<Names> {
        let body = self.get(key, name.path(), Vec::new()).await?;
        let mut names: HashMap<i64, String> = HashMap::new();
        let entries = body.get("data").and_then(|data| data.get(name.as_str()));
        let mut add = |entry: &Value| {
            if let (Some(id), Some(label)) = (entry.get("id").and_then(whole), text(entry, "name"))
            {
                names.insert(id, label);
            }
        };
        match entries {
            Some(Value::Object(map)) => map.values().for_each(&mut add),
            Some(Value::Array(list)) => list.iter().for_each(&mut add),
            _ => {}
        }
        let names: Names = Arc::new(names);
        self.tables.lock().insert(
            name,
            Table {
                names: Arc::clone(&names),
                loaded_at: chrono::Utc::now().timestamp_millis(),
            },
        );
        self.log.debug(format!(
            "TheGamesDB {} table: {} entries",
            name.as_str(),
            names.len()
        ));
        Ok(names)
    }

    /// Lazily loaded id -> name table; a failed load is logged and leaves the names out rather than failing the
    /// fetch.
    async fn table(self: &Arc<Self>, key: &str, name: TableName) -> Names {
        let request = {
            // Held over the look at the loaded tables too: a load that ends in between (its table stored, its request
            // gone) would otherwise be started again, and every call counts against the monthly allowance.
            let mut requests = self.table_requests.lock();
            let stale = {
                let tables = self.tables.lock();
                match tables.get(&name) {
                    Some(table)
                        if chrono::Utc::now().timestamp_millis() - table.loaded_at
                            < TABLE_TTL_MS =>
                    {
                        return Arc::clone(&table.names);
                    }
                    table => table.map(|table| Arc::clone(&table.names)),
                }
            };
            requests
                .entry(name)
                .or_insert_with(|| {
                    let inner = Arc::clone(self);
                    let key = key.to_string();
                    async move {
                        let names =
                            match crate::main_process::caught(inner.load_table(&key, name)).await {
                                Ok(names) => names,
                                Err(err) => {
                                    inner.log.warn(format!(
                                        "TheGamesDB {} table unavailable: {err}",
                                        name.as_str()
                                    ));
                                    stale.unwrap_or_default()
                                }
                            };
                        inner.table_requests.lock().remove(&name);
                        names
                    }
                    .boxed()
                    .shared()
                })
                .clone()
        };
        request.await
    }

    fn remember_games(&self, body: &Value) -> Vec<CachedGame> {
        let include = body.get("include");
        let platforms = platform_names(include);
        let boxart = include.and_then(|include| include.get("boxart"));
        let boxart_base = base_urls(boxart.and_then(|boxart| boxart.get("base_url")));
        let boxart_data = boxart.and_then(|boxart| boxart.get("data"));
        let games = body
            .get("data")
            .and_then(|data| data.get("games"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut entries = Vec::new();
        for game in games.iter().filter_map(TgdbGame::from_json) {
            let id = game.id.to_string();
            let entry = CachedGame {
                boxart: images_of(boxart_data, &id),
                boxart_base: boxart_base.clone(),
                platform_name: game
                    .platform
                    .and_then(|platform| platforms?.get(platform.to_string()))
                    .and_then(|platform| text(platform, "name")),
                game,
            };
            self.remember(&id, entry.clone());
            entries.push(entry);
        }
        entries
    }

    async fn lookup_names(
        self: &Arc<Self>,
        key: &str,
        name: TableName,
        ids: &[i64],
    ) -> Option<Vec<String>> {
        if ids.is_empty() {
            return None;
        }
        let names = self.table(key, name).await;
        let found: IndexSet<String> = ids.iter().filter_map(|id| names.get(id).cloned()).collect();
        (!found.is_empty()).then(|| found.into_iter().collect())
    }

    async fn images(
        &self,
        key: &str,
        id: &str,
    ) -> anyhow::Result<(Option<BaseUrls>, Vec<TgdbImage>)> {
        let params = vec![
            ("games_id", QueryValue::from(id)),
            ("filter[type]", IMAGE_TYPES.into()),
        ];
        match self.get(key, "/v1/Games/Images", params).await {
            Ok(body) => {
                let data = body.get("data");
                Ok((
                    base_urls(data.and_then(|data| data.get("base_url"))),
                    images_of(data.and_then(|data| data.get("images")), id),
                ))
            }
            Err(err) if matches!(status_of(&err), Some(404 | 406)) => Ok((None, Vec::new())),
            Err(err) => Err(err),
        }
    }
}

/// The TheGamesDB scraper (`create_the_games_db_scraper`).
pub struct TheGamesDbScraper {
    inner: Arc<Inner>,
}

pub fn create_the_games_db_scraper(options: TheGamesDbOptions) -> TheGamesDbScraper {
    TheGamesDbScraper {
        inner: Arc::new(Inner {
            base_url: options
                .base_url
                .as_deref()
                .unwrap_or(TGDB_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            limiter: options
                .limiter
                .unwrap_or_else(|| Arc::new(RateLimiter::new(2.0, 2.0))),
            log: options
                .log
                .unwrap_or_else(|| create_logger("scrapers:thegamesdb")),
            now: options
                .now
                .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis())),
            http: options.http.unwrap_or_default(),
            paused_until: Mutex::new(0),
            cache: Mutex::default(),
            tables: Mutex::default(),
            table_requests: Mutex::default(),
        }),
    }
}

#[async_trait]
impl Scraper for TheGamesDbScraper {
    fn id(&self) -> ScraperId {
        ScraperId::Thegamesdb
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        !api_key(settings).is_empty()
    }

    fn available(&self) -> bool {
        self.inner.available()
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let name = search_name_for(game, query);
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let platform_id =
            platform_id_for(PlatformScraper::Thegamesdb, &platform_key_for_game(game));
        let body = self
            .inner
            .get(
                &api_key(settings),
                "/v1.1/Games/ByGameName",
                vec![
                    ("name", name.into()),
                    ("fields", GAME_FIELDS.into()),
                    ("include", "boxart,platform".into()),
                    ("filter[platform]", platform_id.into()),
                ],
            )
            .await?;
        Ok(self
            .inner
            .remember_games(&body)
            .iter()
            .take(MAX_CANDIDATES)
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
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            anyhow::bail!("{SERVICE}: invalid game id {id}");
        }
        let inner = &self.inner;
        let key = api_key(settings);
        let cached = inner.cache.lock().get(id).cloned();
        let entry = match cached {
            Some(entry) => entry,
            None => {
                let body = inner
                    .get(
                        &key,
                        "/v1/Games/ByGameID",
                        vec![
                            ("id", id.into()),
                            ("fields", GAME_FIELDS.into()),
                            ("include", "boxart,platform".into()),
                        ],
                    )
                    .await?;
                inner
                    .remember_games(&body)
                    .into_iter()
                    .find(|entry| entry.game.id.to_string() == id)
                    .ok_or_else(|| {
                        HttpError::new(
                            format!("{SERVICE}: game {id} not found"),
                            HttpErrorInfo {
                                status: 404,
                                url: format!("{}/v1/Games/ByGameID", inner.base_url),
                                ..HttpErrorInfo::default()
                            },
                        )
                    })?
            }
        };
        let game = &entry.game;
        let (developers, publishers, genres, art) = futures::join!(
            inner.lookup_names(&key, TableName::Developers, &game.developers),
            inner.lookup_names(&key, TableName::Publishers, &game.publishers),
            inner.lookup_names(&key, TableName::Genres, &game.genres),
            inner.images(&key, id),
        );
        let (art_base, art_list) = art?;

        let trimmed = |value: &Option<String>| {
            value
                .as_deref()
                .map(js_trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        // TheGamesDB's rating is an age-rating label such as 'E - Everyone', not a score.
        let mut tags: Vec<String> = trimmed(&game.rating).into_iter().collect();
        if trimmed(&game.coop).is_some_and(|coop| coop.to_lowercase() == "yes") {
            tags.push("Co-op".to_string());
        }
        let metadata = GameMetadata {
            sources: Some(IndexMap::from([("thegamesdb".to_string(), id.to_string())])),
            description: trimmed(&game.overview),
            release_date: game.release_date.clone(),
            developers,
            publishers,
            genres,
            players: game.players.clone().filter(|players| players != "0"),
            tags: (!tags.is_empty()).then_some(tags),
            ..GameMetadata::default()
        };

        let (list, base) = if art_list.is_empty() {
            (&entry.boxart, entry.boxart_base.as_ref())
        } else {
            (&art_list, art_base.as_ref())
        };
        let url_of = |image: Option<&TgdbImage>| image_url(base, image?.filename.as_deref(), None);
        let first = |kind: &str| list.iter().find(|image| image.is(kind));
        let front = list.iter().find(|image| image.is_front()).or_else(|| {
            list.iter()
                .find(|image| image.is("boxart") && image.side.is_none())
        });
        let screenshots: Vec<String> = list
            .iter()
            .filter(|image| image.is("screenshot") || image.is("titlescreen"))
            .filter_map(|image| url_of(Some(image)))
            .take(MAX_SCREENSHOTS)
            .collect();
        let media = ScrapedMedia {
            cover: url_of(front),
            hero: url_of(first("fanart")),
            logo: url_of(first("clearlogo")),
            screenshots: (!screenshots.is_empty()).then_some(screenshots),
            ..ScrapedMedia::default()
        };
        Ok(ScrapedResult {
            title: Some(game.game_title.clone()),
            metadata,
            media,
        })
    }
}

pub static THE_GAMES_DB_SCRAPER: LazyLock<Arc<dyn Scraper>> =
    LazyLock::new(|| Arc::new(create_the_games_db_scraper(TheGamesDbOptions::default())));
