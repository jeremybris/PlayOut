// GOG image formatters by product id (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §7 and §13.7): the
// `images.gog-statics.com/<hash>` base either comes stored with the game (`extra.gogImage`, the owned import's
// `row.image`) or from one `gamesdb.gog.com/platforms/<platform>/external_releases/<id>` JSON per game, which also
// resolves EA / Origin and Ubisoft ids. `_glx_vertical_cover.jpg` is 342x482 (no `_2x` formatter exists), `_1600` is
// the hero, `_glx_square_icon_v2` the icon; `api.gog.com/v2/games/<id>` `boxArtImage` (171x241) is the last resort.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Game, Settings};
use regex::{NoExpand, Regex};
use serde_json::Value;

use super::{encode_uri_component, id_of, is_http_url};
use crate::logger::Logger;
use crate::scrapers::http::{
    http_json, redact_url, HttpError, HttpOptions, Limiter, RateLimiter, RequestInit,
};
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};
use crate::util::text::js_trim;

pub const GAMESDB_BASE_URL: &str = "https://gamesdb.gog.com";
pub const GOG_API_BASE_URL: &str = "https://api.gog.com";

const SOURCE_ID: ArtSourceId = ArtSourceId::GogImages;

/// A platform gamesdb resolves releases under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GamesDbPlatform {
    Gog,
    Steam,
    Origin,
    Uplay,
}

impl GamesDbPlatform {
    pub const fn as_str(&self) -> &'static str {
        match self {
            GamesDbPlatform::Gog => "gog",
            GamesDbPlatform::Steam => "steam",
            GamesDbPlatform::Origin => "origin",
            GamesDbPlatform::Uplay => "uplay",
        }
    }
}

/// A gamesdb platform and the game's id on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GamesDbKey {
    pub platform: GamesDbPlatform,
    pub id: String,
}

struct Formatter {
    formatter: &'static str,
    ext: &'static str,
    width: u32,
    height: u32,
}

/// `{ formatter, ext }` per kind, best first, applied to a `url_format` or a stored image base.
fn formatters_of(kind: ArtKind) -> Option<&'static [Formatter]> {
    match kind {
        ArtKind::Cover => Some(&[Formatter {
            formatter: "glx_vertical_cover",
            ext: "jpg",
            width: 342,
            height: 482,
        }]),
        ArtKind::Hero => Some(&[Formatter {
            formatter: "1600",
            ext: "jpg",
            width: 1600,
            height: 650,
        }]),
        ArtKind::Icon => Some(&[Formatter {
            formatter: "glx_square_icon_v2",
            ext: "jpg",
            width: 112,
            height: 112,
        }]),
        _ => None,
    }
}

#[derive(Clone, Default)]
pub struct GogImagesOptions {
    pub games_db_base_url: Option<String>,
    pub gog_api_base_url: Option<String>,
    /// Shared with other callers of the GOG hosts when the metadata service wires one in; default 5 req / s.
    pub limiter: Option<Arc<RateLimiter>>,
    /// Also resolve plain Steam appids through gamesdb (one JSON per game). Off by default: `steam-cdn` already serves
    /// them without a request, so this only pays off for the ~8 % of appids the CDN lacks.
    pub include_steam: Option<bool>,
    pub log: Option<Logger>,
}

static FORMATTER_SLOT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"_?\{formatter\}").expect("static regex"));

/// `//images-4.gog-statics.com/<hash>` or `https://images.gog.com/<hash>{formatter}.{ext}?namespace=gamesdb` -> a
/// concrete image URL. gamesdb templates leave the `_` to the formatter; others carry it (`<hash>_{formatter}`).
pub fn gog_formatted_url(base: &str, formatter: &str, ext: &str) -> Option<String> {
    let mut url = js_trim(base).to_string();
    if url.is_empty() {
        return None;
    }
    if url.starts_with("//") {
        url = format!("https:{url}");
    }
    if !is_http_url(&url) {
        return None;
    }
    if url.contains("{formatter}") {
        // PORT-NOTE: the formatter and the extension are put in as they are (JS `replace` would read a `$` in
        // them as a replacement pattern; none of the formatters has one).
        let with_formatter = FORMATTER_SLOT.replace(&url, NoExpand(&format!("_{formatter}")));
        return Some(with_formatter.replacen("{ext}", ext, 1));
    }
    Some(format!("{url}_{formatter}.{ext}"))
}

/// The gamesdb platform and id a game can be resolved under, best first.
pub fn games_db_keys_of(ids: &ArtIds, include_steam: impl Into<Option<bool>>) -> Vec<GamesDbKey> {
    let include_steam = include_steam.into().unwrap_or(false);
    let mut keys: Vec<GamesDbKey> = Vec::new();
    if let Some(id) = id_of(&ids.gog_product_id) {
        keys.push(GamesDbKey {
            platform: GamesDbPlatform::Gog,
            id: id.to_string(),
        });
    }
    if let Some(id) = id_of(&ids.ea_offer_id) {
        keys.push(GamesDbKey {
            platform: GamesDbPlatform::Origin,
            id: id.to_string(),
        });
    }
    if let Some(id) = id_of(&ids.ubisoft_id) {
        keys.push(GamesDbKey {
            platform: GamesDbPlatform::Uplay,
            id: id.to_string(),
        });
    }
    if include_steam {
        if let Some(app_id) = ids.steam_app_id.filter(|id| *id != 0) {
            keys.push(GamesDbKey {
                platform: GamesDbPlatform::Steam,
                id: app_id.to_string(),
            });
        }
    }
    keys
}

fn stored_image(game: &Game) -> Option<String> {
    let value = game.extra.as_ref()?.get("gogImage")?.as_str()?;
    let trimmed = js_trim(value);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `images.<key>?.url_format` when it is a non-empty text.
fn url_format(images: &Value, key: &str) -> Option<String> {
    images
        .get(key)?
        .get("url_format")?
        .as_str()
        .filter(|format| !format.is_empty())
        .map(str::to_string)
}

/// The GOG images source (`createGogImagesSource(options)`).
pub struct GogImagesSource {
    log: Option<Logger>,
    games_db: String,
    gog_api: String,
    limiter: Arc<RateLimiter>,
    include_steam: bool,
}

pub fn create_gog_images_source(options: GogImagesOptions) -> GogImagesSource {
    GogImagesSource {
        log: options.log,
        games_db: options
            .games_db_base_url
            .as_deref()
            .unwrap_or(GAMESDB_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        gog_api: options
            .gog_api_base_url
            .as_deref()
            .unwrap_or(GOG_API_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        limiter: options
            .limiter
            .unwrap_or_else(|| Arc::new(RateLimiter::new(5.0, Some(5.0)))),
        include_steam: options.include_steam.unwrap_or(false),
    }
}

impl GogImagesSource {
    async fn fetch_json(&self, url: &str) -> Option<Value> {
        let answer = http_json::<Value>(
            url,
            RequestInit::default(),
            HttpOptions {
                limiter: Some(Arc::clone(&self.limiter) as Arc<dyn Limiter>),
                retries: Some(1),
                log: self.log.clone(),
                ..Default::default()
            },
        )
        .await
        .map_err(anyhow::Error::from);
        match answer {
            Ok(value) => Some(value),
            Err(err) => {
                let not_found = err
                    .downcast_ref::<HttpError>()
                    .is_some_and(|http| http.status as i64 == 404);
                if !not_found {
                    if let Some(log) = &self.log {
                        log.debug(format!("gog-images: {}: {err}", redact_url(url)));
                    }
                }
                None
            }
        }
    }

    /// Image bases per kind for a game: the stored hash first, then one gamesdb lookup.
    async fn bases(&self, game: &Game, ids: &ArtIds) -> HashMap<ArtKind, String> {
        if let Some(stored) = stored_image(game) {
            return HashMap::from([
                (ArtKind::Cover, stored.clone()),
                (ArtKind::Hero, stored.clone()),
                (ArtKind::Icon, stored),
            ]);
        }
        for key in games_db_keys_of(ids, self.include_steam) {
            let release = self
                .fetch_json(&format!(
                    "{}/platforms/{}/external_releases/{}",
                    self.games_db,
                    key.platform.as_str(),
                    encode_uri_component(&key.id)
                ))
                .await;
            let Some(release) = release else {
                continue;
            };
            // `release.game ?? release`
            let images = match release.get("game") {
                None | Some(Value::Null) => &release,
                Some(game) => game,
            };
            let mut out: HashMap<ArtKind, String> = HashMap::new();
            if let Some(format) = url_format(images, "vertical_cover") {
                out.insert(ArtKind::Cover, format);
            }
            if let Some(format) = url_format(images, "background") {
                out.insert(ArtKind::Hero, format);
            }
            if let Some(format) = url_format(images, "square_icon") {
                out.insert(ArtKind::Icon, format);
            }
            if !out.is_empty() {
                return out;
            }
        }
        HashMap::new()
    }

    async fn box_art(&self, ids: &ArtIds) -> Option<String> {
        let product_id = id_of(&ids.gog_product_id)?;
        let v2 = self
            .fetch_json(&format!(
                "{}/v2/games/{}",
                self.gog_api,
                encode_uri_component(product_id)
            ))
            .await?;
        v2.get("_links")?
            .get("boxArtImage")?
            .get("href")?
            .as_str()
            .filter(|href| !href.is_empty() && is_http_url(href))
            .map(str::to_string)
    }
}

#[async_trait]
impl DirectArtSource for GogImagesSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    fn batch_size(&self) -> usize {
        1
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn has_id_for(&self, ids: &ArtIds) -> Option<bool> {
        Some(!games_db_keys_of(ids, self.include_steam).is_empty())
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        for ArtGame { game, ids } in games {
            if stored_image(game).is_none() && games_db_keys_of(ids, self.include_steam).is_empty()
            {
                continue;
            }
            let found = self.bases(game, ids).await;
            let mut result = ArtCandidates::default();
            for &kind in kinds {
                let (Some(base), Some(formatters)) = (found.get(&kind), formatters_of(kind)) else {
                    continue;
                };
                let mut list: Vec<ArtCandidate> = Vec::new();
                for f in formatters {
                    if let Some(url) = gog_formatted_url(base, f.formatter, f.ext) {
                        list.push(ArtCandidate {
                            kind,
                            source: SOURCE_ID,
                            path: None,
                            url: Some(url),
                            width: Some(f.width),
                            height: Some(f.height),
                            policy: None,
                        });
                    }
                }
                if !list.is_empty() {
                    result.insert(kind, list);
                }
            }
            if kinds.contains(&ArtKind::Cover) && result.get(&ArtKind::Cover).is_none() {
                if let Some(href) = self.box_art(ids).await {
                    result.insert(
                        ArtKind::Cover,
                        vec![ArtCandidate {
                            kind: ArtKind::Cover,
                            source: SOURCE_ID,
                            path: None,
                            url: Some(href),
                            width: Some(171),
                            height: Some(241),
                            policy: None,
                        }],
                    );
                }
            }
            if !result.is_empty() {
                out.insert(game.id.clone(), result);
            }
        }
        Ok(out)
    }
}
