// SteamGridDB API v2 (docs/research/metadata-apis.md section 1): artwork only - grids (covers), heroes, logos, icons.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use futures::future::{join_all, BoxFuture, Shared};
use futures::FutureExt;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, GameMetadata, MetadataCandidate, ScraperId, Settings, SourceId,
};
use serde_json::Value;

use super::candidate_match::same_title_key;
use super::http::{
    build_url, http_json, service_error, HttpError, HttpErrorInfo, HttpOptions, Limiter,
    QueryValue, RateLimiter, RequestInit,
};
use super::platform_ids::search_name_for;
use super::types::{ScrapedMedia, ScrapedResult, Scraper};
use crate::logger::{create_logger, Logger};
use crate::util::google_drive::encode_uri_component;
use crate::util::text::js_trim;

pub const SGDB_BASE_URL: &str = "https://www.steamgriddb.com/api/v2";
const SERVICE: &str = "SteamGridDB";
const MAX_CANDIDATES: usize = 15;
/// How many `/games/id/{id}` answers are kept.
const MAX_BY_ID: usize = 64;

/// A game record, as far as it is read. PORT-NOTE: the TS cast the JSON unchecked; a record without a numeric id is
/// left out here instead of becoming a candidate with the id "undefined".
#[derive(Debug, Clone, PartialEq)]
struct SgdbGame {
    id: i64,
    name: String,
    /// Unix seconds.
    release_date: Option<f64>,
}

impl SgdbGame {
    fn from_json(value: &Value) -> Option<SgdbGame> {
        Some(SgdbGame {
            id: whole(value.get("id")?)?,
            name: value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            // 0 is no date (`!seconds`).
            release_date: value
                .get("release_date")
                .and_then(Value::as_f64)
                .filter(|seconds| *seconds != 0.0),
        })
    }
}

/// An image of a list, as far as it is read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SgdbImage {
    pub id: i64,
    pub url: String,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub mime: Option<String>,
}

impl SgdbImage {
    /// None for an entry without a URL (nothing to download).
    pub fn from_json(value: &Value) -> Option<SgdbImage> {
        Some(SgdbImage {
            id: value.get("id").and_then(whole).unwrap_or_default(),
            url: value.get("url")?.as_str()?.to_string(),
            width: value.get("width").and_then(Value::as_f64),
            height: value.get("height").and_then(Value::as_f64),
            mime: value
                .get("mime")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

/// The API's image lists (the path segment of each).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageKind {
    Grids,
    Heroes,
    Logos,
    Icons,
}

impl ImageKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ImageKind::Grids => "grids",
            ImageKind::Heroes => "heroes",
            ImageKind::Logos => "logos",
            ImageKind::Icons => "icons",
        }
    }
}

const IMAGE_KINDS: [ImageKind; 4] = [
    ImageKind::Grids,
    ImageKind::Heroes,
    ImageKind::Logos,
    ImageKind::Icons,
];

const ART_KINDS: &[ArtKind] = &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon];

fn image_kind_of(kind: ArtKind) -> Option<ImageKind> {
    match kind {
        ArtKind::Cover => Some(ImageKind::Grids),
        ArtKind::Hero => Some(ImageKind::Heroes),
        ArtKind::Logo => Some(ImageKind::Logos),
        ArtKind::Icon => Some(ImageKind::Icons),
        ArtKind::Screenshot => None,
    }
}

/// Filters shared by every image list: static, family-friendly images only.
const COMMON_IMAGE_PARAMS: &[(&str, &str)] = &[
    ("types", "static"),
    ("nsfw", "false"),
    ("humor", "false"),
    ("epilepsy", "false"),
];

fn image_query(kind: ImageKind) -> &'static [(&'static str, &'static str)] {
    match kind {
        ImageKind::Grids => &[
            ("dimensions", "600x900,342x482,660x930"),
            ("mimes", "image/png,image/jpeg,image/webp"),
            ("limit", "20"),
        ],
        ImageKind::Heroes => &[
            ("dimensions", "1920x620,3840x1240,1600x650"),
            ("mimes", "image/png,image/jpeg,image/webp"),
            ("limit", "10"),
        ],
        ImageKind::Logos => &[("mimes", "image/png,image/webp"), ("limit", "10")],
        ImageKind::Icons => &[
            ("mimes", "image/png,image/vnd.microsoft.icon"),
            ("limit", "10"),
        ],
    }
}

/// Preferred (width, height) order per kind; images keep the API's score order within the same rank.
fn preferred_sizes(kind: ImageKind) -> &'static [(f64, f64)] {
    match kind {
        ImageKind::Grids => &[(600.0, 900.0), (660.0, 930.0), (342.0, 482.0)],
        ImageKind::Heroes => &[(1920.0, 620.0), (3840.0, 1240.0), (1600.0, 650.0)],
        ImageKind::Logos | ImageKind::Icons => &[],
    }
}

#[derive(Clone, Default)]
pub struct SteamGridDbOptions {
    pub base_url: Option<String>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub log: Option<Logger>,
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

fn unix_to_iso_date(seconds: Option<f64>) -> Option<String> {
    let seconds = seconds.filter(|s| *s != 0.0 && s.is_finite())?;
    let date = chrono::DateTime::from_timestamp_millis((seconds * 1000.0) as i64)?;
    Some(date.format("%Y-%m-%d").to_string())
}

/// The Steam app id to resolve the game by, when the game came from Steam.
fn steam_app_id_of(game: &Game) -> Option<String> {
    let from_extra = game
        .extra
        .as_ref()
        .and_then(|extra| extra.get("steamAppId"))
        .filter(|value| !value.is_null() && value.as_str() != Some(""));
    let id = match from_extra {
        Some(Value::String(text)) => text.clone(),
        // Anything but a string or a whole number is no app id.
        Some(value) => whole(value)?.to_string(),
        None if game.source == SourceId::Steam => game.external_id.clone(),
        None => return None,
    };
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

fn rank_of(kind: ImageKind, image: &SgdbImage) -> usize {
    let png = image.mime.as_deref() == Some("image/png");
    match kind {
        ImageKind::Logos => usize::from(!png),
        ImageKind::Icons => {
            let width = image.width.unwrap_or(0.0);
            // Prefer crisp 128-512 px icons; tiny or huge ones only as a fallback.
            let size_rank = if (128.0..=512.0).contains(&width) {
                0
            } else if width > 512.0 {
                1
            } else {
                2
            };
            (if png { 0 } else { 10 }) + size_rank
        }
        ImageKind::Grids | ImageKind::Heroes => {
            let sizes = preferred_sizes(kind);
            sizes
                .iter()
                .position(|(w, h)| image.width == Some(*w) && image.height == Some(*h))
                .unwrap_or(sizes.len())
        }
    }
}

/// Best image of a list: preferred size / format first, then the API's own score order.
pub fn pick_image(kind: ImageKind, images: &[SgdbImage]) -> Option<&SgdbImage> {
    // `min_by_key` keeps the first of equal ranks.
    images.iter().min_by_key(|image| rank_of(kind, image))
}

/// `text.slice(0, max)`: at most `max` UTF-16 units, never half a character.
fn utf16_prefix(text: &str, max: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        units += c.len_utf16();
        if units > max {
            return &text[..index];
        }
    }
    text
}

fn describe(err: &HttpError) -> Option<String> {
    match err.status {
        401 => Some("invalid API key".to_string()),
        403 => Some("access denied; check the API key".to_string()),
        404 => Some("not found".to_string()),
        400 => {
            let body = err.body.as_deref().filter(|body| !body.is_empty());
            Some(match body {
                Some(body) => format!("bad request ({})", utf16_prefix(body, 120)),
                None => "bad request".to_string(),
            })
        }
        _ => None,
    }
}

fn is_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<HttpError>()
        .is_some_and(|http| http.status == 404)
}

/// The error of a shared lookup for one of its waiters: still an [`HttpError`] when it was one.
fn shared_error(err: &anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<HttpError>() {
        Some(http) => http.clone().into(),
        None => anyhow::anyhow!("{err:#}"),
    }
}

fn api_key(settings: &Settings) -> String {
    js_trim(&settings.scrapers.steamgriddb.api_key).to_string()
}

fn to_candidate(game: &SgdbGame) -> MetadataCandidate {
    MetadataCandidate {
        scraper: ScraperId::Steamgriddb,
        external_id: game.id.to_string(),
        title: game.name.clone(),
        by_id: None,
        alt_titles: None,
        release_date: unix_to_iso_date(game.release_date),
        platform: None,
        platform_ids: None,
        cover: None,
    }
}

type GameLookup = Shared<BoxFuture<'static, Result<Option<SgdbGame>, Arc<anyhow::Error>>>>;

struct Inner {
    base_url: String,
    limiter: Arc<RateLimiter>,
    log: Logger,
    /// `/games/id/{id}` lookups, in flight or answered.
    by_id_cache: Mutex<IndexMap<String, GameLookup>>,
}

impl Inner {
    /// The `data` of an API answer.
    async fn get(
        &self,
        api_key: &str,
        path: &str,
        params: &[(&str, &str)],
    ) -> anyhow::Result<Value> {
        let params: Vec<(&str, QueryValue)> = params
            .iter()
            .map(|(name, value)| (*name, QueryValue::from(*value)))
            .collect();
        let url = build_url(&format!("{}{path}", self.base_url), &params)?;
        let init = RequestInit {
            headers: IndexMap::from([("Authorization".to_string(), format!("Bearer {api_key}"))]),
            ..RequestInit::default()
        };
        let options = HttpOptions {
            limiter: Some(Arc::clone(&self.limiter) as Arc<dyn Limiter>),
            log: Some(self.log.clone()),
            ..HttpOptions::default()
        };
        let body = match http_json::<Value>(&url, init, options).await {
            Ok(body) => body,
            Err(err) => {
                return Err(match err.downcast::<HttpError>() {
                    Ok(http) => service_error(SERVICE, &http, Some(&describe)).into(),
                    Err(other) => other,
                })
            }
        };
        let success = body.get("success").and_then(Value::as_bool) == Some(true);
        match body.get("data") {
            Some(data) if success => Ok(data.clone()),
            _ => {
                let errors: Vec<&str> = body
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|errors| errors.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let text = errors.join("; ");
                let text = if text.is_empty() {
                    "request failed"
                } else {
                    text.as_str()
                };
                Err(HttpError::new(
                    format!("{SERVICE}: {text}"),
                    HttpErrorInfo {
                        status: 200,
                        url,
                        ..HttpErrorInfo::default()
                    },
                )
                .into())
            }
        }
    }

    async fn by_steam_app_id(
        &self,
        api_key: &str,
        app_id: &str,
    ) -> anyhow::Result<Option<MetadataCandidate>> {
        match self
            .get(api_key, &format!("/games/steam/{app_id}"), &[])
            .await
        {
            Ok(data) => Ok(SgdbGame::from_json(&data).as_ref().map(to_candidate)),
            Err(err) if is_not_found(&err) => {
                self.log
                    .debug(format!("no SteamGridDB game for Steam app {app_id}"));
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// `/games/id/{id}` (None for a game SteamGridDB no longer has); the last few are kept, so title_of + year_of
    /// ask once.
    async fn game_by_id(
        self: &Arc<Self>,
        api_key: &str,
        external_id: &str,
    ) -> anyhow::Result<Option<SgdbGame>> {
        let lookup = {
            let mut cache = self.by_id_cache.lock();
            match cache.get(external_id) {
                Some(found) => found.clone(),
                None => {
                    let inner = Arc::clone(self);
                    let key = api_key.to_string();
                    let id = external_id.to_string();
                    let lookup: GameLookup = async move {
                        let path = format!("/games/id/{}", encode_uri_component(&id));
                        match crate::main_process::caught(inner.get(&key, &path, &[])).await {
                            Ok(data) => Ok(SgdbGame::from_json(&data)),
                            Err(err) => {
                                inner.by_id_cache.lock().shift_remove(&id);
                                if is_not_found(&err) {
                                    Ok(None)
                                } else {
                                    Err(Arc::new(err))
                                }
                            }
                        }
                    }
                    .boxed()
                    .shared();
                    cache.insert(external_id.to_string(), lookup.clone());
                    if cache.len() > MAX_BY_ID {
                        cache.shift_remove_index(0);
                    }
                    lookup
                }
            }
        };
        lookup.await.map_err(|err| shared_error(&err))
    }

    async fn by_name(
        self: &Arc<Self>,
        api_key: &str,
        name: &str,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let path = format!("/search/autocomplete/{}", encode_uri_component(name));
        let data = self.get(api_key, &path, &[]).await?;
        let games: Vec<SgdbGame> = data
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .take(MAX_CANDIDATES)
            .filter_map(SgdbGame::from_json)
            .collect();
        // Several games of one name ("SSX" of 2000 and its 2012 reboot): only a release year tells them apart, and
        // the search does not always give one (its documented answer has none). Those games are looked up by id,
        // which does.
        let mut same_name: HashMap<String, usize> = HashMap::new();
        for game in &games {
            *same_name.entry(same_title_key(&game.name)).or_default() += 1;
        }
        let same_name = &same_name;
        let dated = join_all(games.into_iter().map(|mut game| async move {
            let copies = same_name
                .get(&same_title_key(&game.name))
                .copied()
                .unwrap_or(0);
            if game.release_date.is_none() && copies >= 2 {
                if let Ok(Some(full)) = self.game_by_id(api_key, &game.id.to_string()).await {
                    game.release_date = full.release_date;
                }
            }
            game
        }))
        .await;
        Ok(dated.iter().map(to_candidate).collect())
    }

    async fn images(
        &self,
        api_key: &str,
        kind: ImageKind,
        game_id: &str,
        wanted: &HashSet<ImageKind>,
    ) -> anyhow::Result<Vec<SgdbImage>> {
        if !wanted.contains(&kind) {
            return Ok(Vec::new());
        }
        let params = [image_query(kind), COMMON_IMAGE_PARAMS].concat();
        let path = format!("/{}/game/{game_id}", kind.as_str());
        match self.get(api_key, &path, &params).await {
            Ok(data) => Ok(data
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(SgdbImage::from_json)
                .collect()),
            Err(err) if is_not_found(&err) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }
}

/// The SteamGridDB scraper (`create_steam_grid_db_scraper`).
pub struct SteamGridDbScraper {
    inner: Arc<Inner>,
}

pub fn create_steam_grid_db_scraper(options: SteamGridDbOptions) -> SteamGridDbScraper {
    SteamGridDbScraper {
        inner: Arc::new(Inner {
            base_url: options
                .base_url
                .as_deref()
                .unwrap_or(SGDB_BASE_URL)
                .trim_end_matches('/')
                .to_string(),
            limiter: options
                .limiter
                .unwrap_or_else(|| Arc::new(RateLimiter::new(3.0, 3.0))),
            log: options
                .log
                .unwrap_or_else(|| create_logger("scrapers:steamgriddb")),
            by_id_cache: Mutex::default(),
        }),
    }
}

#[async_trait]
impl Scraper for SteamGridDbScraper {
    fn id(&self) -> ScraperId {
        ScraperId::Steamgriddb
    }

    fn art_kinds(&self) -> Option<&'static [ArtKind]> {
        Some(ART_KINDS)
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        !api_key(settings).is_empty()
    }

    async fn id_match_of(
        &self,
        game: &Game,
        settings: &Settings,
    ) -> anyhow::Result<Option<Option<String>>> {
        let Some(app_id) = steam_app_id_of(game) else {
            return Ok(None);
        };
        if !self.is_configured(settings) {
            return Ok(None);
        }
        let found = self
            .inner
            .by_steam_app_id(&api_key(settings), &app_id)
            .await?;
        Ok(Some(found.map(|candidate| candidate.external_id)))
    }

    async fn title_of(
        &self,
        external_id: &str,
        settings: &Settings,
    ) -> Option<anyhow::Result<Option<Vec<String>>>> {
        let found = self.inner.game_by_id(&api_key(settings), external_id).await;
        Some(found.map(|game| {
            game.filter(|game| !game.name.is_empty())
                .map(|game| vec![game.name])
        }))
    }

    async fn year_of(
        &self,
        external_id: &str,
        settings: &Settings,
    ) -> Option<anyhow::Result<Option<i32>>> {
        let found = self.inner.game_by_id(&api_key(settings), external_id).await;
        Some(found.map(|game| unix_to_iso_date(game?.release_date)?.get(..4)?.parse().ok()))
    }

    async fn search(
        &self,
        game: &Game,
        settings: &Settings,
        query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        let key = api_key(settings);
        if key.is_empty() {
            return Err(HttpError::new(
                format!("{SERVICE}: API key not configured"),
                HttpErrorInfo {
                    status: 401,
                    url: self.inner.base_url.clone(),
                    ..HttpErrorInfo::default()
                },
            )
            .into());
        }
        let app_id = match query {
            Some(query) if !query.is_empty() => None,
            _ => steam_app_id_of(game),
        };
        if let Some(app_id) = app_id {
            if let Some(direct) = self.inner.by_steam_app_id(&key, &app_id).await? {
                return Ok(vec![MetadataCandidate {
                    by_id: Some(true),
                    ..direct
                }]);
            }
        }
        let name = search_name_for(game, query);
        if name.is_empty() {
            return Ok(Vec::new());
        }
        self.inner.by_name(&key, &name).await
    }

    async fn fetch(
        &self,
        _game: &Game,
        candidate: &MetadataCandidate,
        settings: &Settings,
        kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        let game_id = candidate.external_id.as_str();
        let key = api_key(settings);
        // The full lane names the kinds the game is still missing (the cover lane's answer is reused as it is), so
        // a game that only lacks an icon costs one request instead of four.
        let wanted: HashSet<ImageKind> = match kinds {
            Some(kinds) if !kinds.is_empty() => kinds
                .iter()
                .filter_map(|kind| image_kind_of(*kind))
                .collect(),
            _ => IMAGE_KINDS.into_iter().collect(),
        };
        let list = |kind: ImageKind| self.inner.images(&key, kind, game_id, &wanted);
        let (grids, heroes, logos, icons) = futures::try_join!(
            list(ImageKind::Grids),
            list(ImageKind::Heroes),
            list(ImageKind::Logos),
            list(ImageKind::Icons),
        )?;
        let url_of = |kind: ImageKind, images: &[SgdbImage]| {
            pick_image(kind, images).map(|image| image.url.clone())
        };
        let media = ScrapedMedia {
            cover: url_of(ImageKind::Grids, &grids),
            hero: url_of(ImageKind::Heroes, &heroes),
            logo: url_of(ImageKind::Logos, &logos),
            icon: url_of(ImageKind::Icons, &icons),
            ..ScrapedMedia::default()
        };
        self.inner.log.debug(format!(
            "SteamGridDB game {game_id}: {} grids, {} heroes, {} logos, {} icons",
            grids.len(),
            heroes.len(),
            logos.len(),
            icons.len()
        ));
        Ok(ScrapedResult {
            title: Some(candidate.title.clone()),
            metadata: GameMetadata {
                sources: Some(IndexMap::from([(
                    "steamgriddb".to_string(),
                    game_id.to_string(),
                )])),
                release_date: candidate
                    .release_date
                    .clone()
                    .filter(|date| !date.is_empty()),
                ..GameMetadata::default()
            },
            media,
        })
    }
}

/// The one SteamGridDB token bucket of the app (3 req / s): the scraper's search + fetch and
/// `direct_art/steamgriddb_platform.rs`'s batched platform lookups share it, so the cover lane's keyless searches
/// and the batches for games with ids never add up to twice the allowed rate.
pub static STEAM_GRID_DB_LIMITER: LazyLock<Arc<RateLimiter>> =
    LazyLock::new(|| Arc::new(RateLimiter::new(3.0, 3.0)));

pub static STEAM_GRID_DB_SCRAPER: LazyLock<Arc<dyn Scraper>> = LazyLock::new(|| {
    Arc::new(create_steam_grid_db_scraper(SteamGridDbOptions {
        limiter: Some(Arc::clone(&STEAM_GRID_DB_LIMITER)),
        ..SteamGridDbOptions::default()
    }))
});
