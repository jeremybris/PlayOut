// SteamGridDB by platform id (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §1 and §13.7): one
// `GET /grids/{platform}/<id,id,...>` per batch of 50 returns the top voted 600x900 grid per game without the
// name search; `/heroes`, `/logos` and `/icons` do the same for the full lane. Platforms: `steam` (appid),
// `egs` (Epic appName), `origin` (EA offer id), `bnet` (Battle.net product code), `uplay` (Ubisoft id).

use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{encode_uri_component, id_of, js_truthy};
use crate::logger::Logger;
use crate::scrapers::http::{
    build_url, http_json, redact_url, HttpOptions, Limiter, RateLimiter, RequestInit,
};
use crate::scrapers::steamgriddb::{SGDB_BASE_URL, STEAM_GRID_DB_LIMITER};
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};
use crate::util::text::js_trim;

pub const SGDB_PLATFORM_BATCH: usize = 50;

const SOURCE_ID: ArtSourceId = ArtSourceId::SteamgriddbPlatform;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SgdbPlatform {
    #[serde(rename = "steam")]
    Steam,
    #[serde(rename = "egs")]
    Egs,
    #[serde(rename = "origin")]
    Origin,
    #[serde(rename = "bnet")]
    Bnet,
    #[serde(rename = "uplay")]
    Uplay,
}

impl SgdbPlatform {
    pub const fn as_str(&self) -> &'static str {
        match self {
            SgdbPlatform::Steam => "steam",
            SgdbPlatform::Egs => "egs",
            SgdbPlatform::Origin => "origin",
            SgdbPlatform::Bnet => "bnet",
            SgdbPlatform::Uplay => "uplay",
        }
    }
}

impl std::str::FromStr for SgdbPlatform {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "steam" => Ok(SgdbPlatform::Steam),
            "egs" => Ok(SgdbPlatform::Egs),
            "origin" => Ok(SgdbPlatform::Origin),
            "bnet" => Ok(SgdbPlatform::Bnet),
            "uplay" => Ok(SgdbPlatform::Uplay),
            other => Err(anyhow::anyhow!("unknown SgdbPlatform: {other}")),
        }
    }
}

struct Endpoint {
    path: &'static str,
    dimensions: Option<&'static str>,
}

/// Endpoint and filters per kind.
fn endpoint_of(kind: ArtKind) -> Option<Endpoint> {
    match kind {
        ArtKind::Cover => Some(Endpoint {
            path: "grids",
            dimensions: Some("600x900"),
        }),
        ArtKind::Hero => Some(Endpoint {
            path: "heroes",
            dimensions: Some("1920x620,3840x1240"),
        }),
        ArtKind::Logo => Some(Endpoint {
            path: "logos",
            dimensions: None,
        }),
        ArtKind::Icon => Some(Endpoint {
            path: "icons",
            dimensions: None,
        }),
        _ => None,
    }
}

/// One image of a SteamGridDB answer.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SgdbImage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub humor: Option<bool>,
}

fn size_field(value: &Value, key: &str) -> Option<u32> {
    let n = value.get(key).and_then(Value::as_f64)?;
    if n.is_finite() && n >= 0.0 && n <= f64::from(u32::MAX) {
        Some(n as u32)
    } else {
        None
    }
}

impl SgdbImage {
    /// An image as the API answers it, read field by field (the TS cast the JSON unchecked): a field of another
    /// type than expected is left out, the `nsfw` / `humor` flags count by their truthiness.
    fn from_value(value: &Value) -> SgdbImage {
        SgdbImage {
            id: value.get("id").and_then(Value::as_i64),
            score: value.get("score").and_then(Value::as_f64),
            url: value.get("url").and_then(Value::as_str).map(str::to_string),
            width: size_field(value, "width"),
            height: size_field(value, "height"),
            nsfw: value.get("nsfw").map(js_truthy),
            humor: value.get("humor").map(js_truthy),
        }
    }
}

#[derive(Clone, Default)]
pub struct SteamGridDbPlatformOptions {
    pub base_url: Option<String>,
    /// The token bucket; default `steamgriddb.rs`'s `STEAM_GRID_DB_LIMITER`, shared with the scraper (tests inject
    /// their own).
    pub limiter: Option<Arc<RateLimiter>>,
    pub log: Option<Logger>,
}

/// A SteamGridDB platform and the game's id on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SgdbKey {
    pub platform: SgdbPlatform,
    pub id: String,
}

/// The (platform, id) pairs a game can be looked up under, best first.
pub fn sgdb_keys_of(ids: &ArtIds) -> Vec<SgdbKey> {
    let mut keys: Vec<SgdbKey> = Vec::new();
    let mut push = |platform: SgdbPlatform, id: String| keys.push(SgdbKey { platform, id });
    if let Some(app_id) = ids.steam_app_id.filter(|id| *id != 0) {
        push(SgdbPlatform::Steam, app_id.to_string());
    }
    if let Some(id) = id_of(&ids.epic_app_name) {
        push(SgdbPlatform::Egs, id.to_string());
    }
    if let Some(id) = id_of(&ids.ea_offer_id) {
        push(SgdbPlatform::Origin, id.to_string());
    }
    if let Some(id) = id_of(&ids.battlenet_code) {
        push(SgdbPlatform::Bnet, id.to_string());
    }
    if let Some(id) = id_of(&ids.ubisoft_id) {
        push(SgdbPlatform::Uplay, id.to_string());
    }
    keys
}

fn images_of(list: Option<&Value>) -> Vec<SgdbImage> {
    list.and_then(Value::as_array)
        .map(|images| images.iter().map(SgdbImage::from_value).collect())
        .unwrap_or_default()
}

/// Per-id image lists in request order, for either response shape. Exported for tests.
///
/// Single id: `data` is the image list; several ids: `data` is one `{ success, data }` per id in request order.
///
/// PORT-NOTE: takes the answer as JSON (the TS type was a private interface over the unchecked JSON); an answer
/// whose `data` is no list has no images.
pub fn split_response(response: &Value, count: usize) -> Vec<Vec<SgdbImage>> {
    let empty: Vec<Value> = Vec::new();
    let data = response
        .get("data")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    if count == 1
        && data
            .iter()
            .all(|d| d.get("data").is_none() && d.get("success").is_none())
    {
        return vec![data.iter().map(SgdbImage::from_value).collect()];
    }
    data.iter()
        .map(|d| {
            if d.get("success") == Some(&Value::Bool(false)) {
                Vec::new()
            } else {
                images_of(d.get("data"))
            }
        })
        .collect()
}

fn best_image(images: &[SgdbImage]) -> Option<&SgdbImage> {
    let mut usable: Vec<&SgdbImage> = images
        .iter()
        .filter(|i| {
            i.url.as_deref().is_some_and(|url| !url.is_empty())
                && !i.nsfw.unwrap_or(false)
                && !i.humor.unwrap_or(false)
        })
        .collect();
    // Stable, like Array.prototype.sort: equal scores keep the API's order.
    usable.sort_by(|a, b| {
        b.score
            .unwrap_or(0.0)
            .partial_cmp(&a.score.unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    usable.first().copied()
}

/// The SteamGridDB platform source (`createSteamGridDbPlatformSource(options)`).
pub struct SteamGridDbPlatformSource {
    log: Option<Logger>,
    base_url: String,
    pub limiter: Arc<RateLimiter>,
}

pub fn create_steam_grid_db_platform_source(
    options: SteamGridDbPlatformOptions,
) -> SteamGridDbPlatformSource {
    SteamGridDbPlatformSource {
        log: options.log,
        base_url: options
            .base_url
            .as_deref()
            .unwrap_or(SGDB_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        limiter: options
            .limiter
            .unwrap_or_else(|| Arc::clone(&STEAM_GRID_DB_LIMITER)),
    }
}

fn api_key(settings: &Settings) -> &str {
    js_trim(&settings.scrapers.steamgriddb.api_key)
}

struct Entry {
    id: String,
    game_id: String,
}

#[async_trait]
impl DirectArtSource for SteamGridDbPlatformSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    fn batch_size(&self) -> usize {
        SGDB_PLATFORM_BATCH
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        !api_key(settings).is_empty()
    }

    fn has_id_for(&self, ids: &ArtIds) -> Option<bool> {
        Some(!sgdb_keys_of(ids).is_empty())
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        let key = api_key(settings);
        if key.is_empty() {
            return Ok(out);
        }
        // One request per platform and kind; a game is asked under its first platform id only.
        let mut by_platform: IndexMap<SgdbPlatform, Vec<Entry>> = IndexMap::new();
        for ArtGame { game, ids } in games {
            let Some(first) = sgdb_keys_of(ids).into_iter().next() else {
                continue;
            };
            by_platform.entry(first.platform).or_default().push(Entry {
                id: first.id,
                game_id: game.id.clone(),
            });
        }
        for (platform, entries) in &by_platform {
            for &kind in kinds {
                let Some(endpoint) = endpoint_of(kind) else {
                    continue;
                };
                let url = build_url(
                    &format!(
                        "{}/{}/{}/{}",
                        self.base_url,
                        endpoint.path,
                        platform.as_str(),
                        entries
                            .iter()
                            .map(|e| encode_uri_component(&e.id))
                            .collect::<Vec<_>>()
                            .join(",")
                    ),
                    &[
                        ("dimensions", endpoint.dimensions.into()),
                        ("types", "static".into()),
                        ("nsfw", "false".into()),
                        ("humor", "false".into()),
                        ("epilepsy", "false".into()),
                    ],
                )?;
                let answer = http_json::<Value>(
                    &url,
                    RequestInit {
                        headers: [("Authorization".to_string(), format!("Bearer {key}"))]
                            .into_iter()
                            .collect(),
                        ..Default::default()
                    },
                    HttpOptions {
                        limiter: Some(Arc::clone(&self.limiter) as Arc<dyn Limiter>),
                        retries: Some(1),
                        log: self.log.clone(),
                        ..Default::default()
                    },
                )
                .await
                .map_err(anyhow::Error::from);
                let response = match answer {
                    Ok(response) => response,
                    Err(err) => {
                        if let Some(log) = &self.log {
                            log.debug(format!("steamgriddb-platform: {}: {err}", redact_url(&url)));
                        }
                        continue;
                    }
                };
                let lists = split_response(&response, entries.len());
                for (i, entry) in entries.iter().enumerate() {
                    let Some(image) = lists.get(i).and_then(|list| best_image(list)) else {
                        continue;
                    };
                    let Some(url) = image.url.clone().filter(|url| !url.is_empty()) else {
                        continue;
                    };
                    let candidate = ArtCandidate {
                        kind,
                        source: SOURCE_ID,
                        path: None,
                        url: Some(url),
                        width: image.width,
                        height: image.height,
                        policy: None,
                    };
                    out.entry(entry.game_id.clone())
                        .or_default()
                        .insert(kind, vec![candidate]);
                }
            }
        }
        Ok(out)
    }
}
