// Xbox / Microsoft Store display catalog by store id (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.7):
// one anonymous `displaycatalog.mp.microsoft.com/v7.0/products?bigIds=<id,...>` request per batch of 20 lists the
// `Images` of each product; `store-images.s-microsoft.com` resizes server-side, so the poster is fetched at
// 600x900 (140 KB) instead of its 617 KB original.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Settings};
use regex::Regex;
use serde_json::Value;

use super::is_http_url;
use crate::logger::Logger;
use crate::scrapers::http::{
    http_json, redact_url, HttpOptions, Limiter, RateLimiter, RequestInit,
};
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};
use crate::util::text::js_trim;

pub const DISPLAYCATALOG_BASE_URL: &str = "https://displaycatalog.mp.microsoft.com/v7.0";
pub const XBOX_CATALOG_BATCH: usize = 20;

const SOURCE_ID: ArtSourceId = ArtSourceId::XboxCatalog;

struct Purposes {
    purposes: &'static [&'static str],
    query: &'static str,
    width: u32,
    height: u32,
}

/// `ImagePurpose` values per kind, best first, with the resize query that fits the kind.
fn purposes_of(kind: ArtKind) -> Option<Purposes> {
    match kind {
        ArtKind::Cover => Some(Purposes {
            purposes: &["Poster", "BoxArt", "BrandedKeyArt"],
            query: "?w=600&h=900&mode=scale&q=90",
            width: 600,
            height: 900,
        }),
        ArtKind::Hero => Some(Purposes {
            purposes: &["SuperHeroArt", "TitledHeroArt", "BrandedKeyArt"],
            query: "?w=1920&mode=scale&q=90",
            width: 1920,
            height: 1080,
        }),
        ArtKind::Logo => Some(Purposes {
            purposes: &["Logo"],
            query: "",
            width: 0,
            height: 0,
        }),
        ArtKind::Icon => Some(Purposes {
            purposes: &["Tile"],
            query: "?w=256&h=256&mode=scale&q=90",
            width: 256,
            height: 256,
        }),
        _ => None,
    }
}

#[derive(Clone, Default)]
pub struct XboxCatalogOptions {
    pub base_url: Option<String>,
    pub limiter: Option<Arc<RateLimiter>>,
    pub market: Option<String>,
    pub log: Option<Logger>,
}

/// An image's `Width` / `Height` when it is a usable number (0 included, as in `spec.width || image.Width`).
fn size_field(image: &Value, key: &str) -> Option<u32> {
    let n = image.get(key).and_then(Value::as_f64)?;
    if n.is_finite() && n >= 0.0 && n <= f64::from(u32::MAX) {
        Some(n as u32)
    } else {
        None
    }
}

/// Candidate URLs per kind from a product's images, best first. Exported for tests.
///
/// PORT-NOTE: takes the product as JSON (the TS type was a private interface over the unchecked JSON).
pub fn xbox_candidates(product: &Value, kinds: &[ArtKind]) -> ArtCandidates {
    let images: Vec<&Value> = product
        .get("LocalizedProperties")
        .and_then(Value::as_array)
        .map(|properties| {
            properties
                .iter()
                .flat_map(|p| {
                    p.get("Images")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                })
                .collect()
        })
        .unwrap_or_default();
    let mut out = ArtCandidates::default();
    for &kind in kinds {
        let Some(spec) = purposes_of(kind) else {
            continue;
        };
        let mut list: Vec<ArtCandidate> = Vec::new();
        for purpose in spec.purposes {
            let found = images.iter().find_map(|image| {
                let uri = image
                    .get("Uri")
                    .and_then(Value::as_str)
                    .filter(|uri| !uri.is_empty())?;
                (image.get("ImagePurpose").and_then(Value::as_str) == Some(*purpose))
                    .then_some((*image, uri))
            });
            let Some((image, uri)) = found else {
                continue;
            };
            let uri = if uri.starts_with("//") {
                format!("https:{uri}")
            } else {
                uri.to_string()
            };
            if !is_http_url(&uri) {
                continue;
            }
            list.push(ArtCandidate {
                kind,
                source: SOURCE_ID,
                path: None,
                url: Some(format!("{uri}{}", spec.query)),
                width: if spec.width != 0 {
                    Some(spec.width)
                } else {
                    size_field(image, "Width")
                },
                height: if spec.height != 0 {
                    Some(spec.height)
                } else {
                    size_field(image, "Height")
                },
                policy: None,
            });
        }
        if !list.is_empty() {
            out.insert(kind, list);
        }
    }
    out
}

static STORE_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]+$").expect("static regex"));

/// The Xbox display catalog source (`createXboxCatalogSource(options)`).
pub struct XboxCatalogSource {
    log: Option<Logger>,
    base_url: String,
    limiter: Arc<RateLimiter>,
    market: String,
}

pub fn create_xbox_catalog_source(options: XboxCatalogOptions) -> XboxCatalogSource {
    XboxCatalogSource {
        log: options.log,
        base_url: options
            .base_url
            .as_deref()
            .unwrap_or(DISPLAYCATALOG_BASE_URL)
            .trim_end_matches('/')
            .to_string(),
        limiter: options
            .limiter
            .unwrap_or_else(|| Arc::new(RateLimiter::new(4.0, Some(4.0)))),
        market: options.market.unwrap_or_else(|| "US".to_string()),
    }
}

#[async_trait]
impl DirectArtSource for XboxCatalogSource {
    fn id(&self) -> ArtSourceId {
        SOURCE_ID
    }

    fn batch_size(&self) -> usize {
        XBOX_CATALOG_BATCH
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        true
    }

    fn has_id_for(&self, ids: &ArtIds) -> Option<bool> {
        Some(STORE_ID_RE.is_match(js_trim(ids.xbox_store_id.as_deref().unwrap_or(""))))
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        let mut by_store_id: IndexMap<String, Vec<String>> = IndexMap::new();
        for ArtGame { game, ids } in games {
            let Some(store_id) = ids.xbox_store_id.as_deref().map(js_trim) else {
                continue;
            };
            if store_id.is_empty() || !STORE_ID_RE.is_match(store_id) {
                continue;
            }
            by_store_id
                .entry(store_id.to_uppercase())
                .or_default()
                .push(game.id.clone());
        }
        if by_store_id.is_empty() {
            return Ok(out);
        }
        let url = format!(
            "{}/products?bigIds={}&market={}&languages=en-US",
            self.base_url,
            by_store_id
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(","),
            self.market
        );
        let answer = http_json::<Value>(
            &url,
            RequestInit {
                headers: [("MS-CV".to_string(), "PlayOut".to_string())]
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
                    log.debug(format!("xbox-catalog: {}: {err}", redact_url(&url)));
                }
                return Ok(out);
            }
        };
        let products = response.get("Products").and_then(Value::as_array);
        for product in products.into_iter().flatten() {
            let game_ids = product
                .get("ProductId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .and_then(|id| by_store_id.get(&id.to_uppercase()));
            let Some(game_ids) = game_ids else {
                continue;
            };
            let result = xbox_candidates(product, kinds);
            if result.is_empty() {
                continue;
            }
            for game_id in game_ids {
                out.insert(game_id.clone(), result.clone());
            }
        }
        Ok(out)
    }
}
