// Epic key images from the launcher's catalog cache (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §13.4):
// `%ProgramData%\Epic\EpicGamesLauncher\Data\Catalog\catcache.bin` is base64 of a JSON array of catalog items
// with `keyImages` on `cdn1.epicgames.com`, so an owned-but-not-installed Epic game gets its cover URL with zero
// requests. Indexed by catalog item id and by `releaseInfo[].appId` (= appName); the owned import hands the same
// `keyImages` to the lane as seeds, this is the offline copy for games imported earlier.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Settings};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{id_of, is_http_url};
use crate::logger::Logger;
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};
use crate::util::paths::known_folders;
use crate::util::text::js_trim;

const SOURCE_ID: ArtSourceId = ArtSourceId::EpicCatalog;

struct KeyImageSpec {
    type_: &'static str,
    query: Option<&'static str>,
    width: u32,
    height: u32,
}

/// Key image types per kind, best first; the resize query keeps covers at 675x900 instead of 1200x1600.
fn key_images_of(kind: ArtKind) -> &'static [KeyImageSpec] {
    match kind {
        ArtKind::Cover => &[
            KeyImageSpec {
                type_: "DieselGameBoxTall",
                query: Some("?w=600&h=900&resize=1"),
                width: 675,
                height: 900,
            },
            KeyImageSpec {
                type_: "OfferImageTall",
                query: Some("?w=600&h=900&resize=1"),
                width: 675,
                height: 900,
            },
        ],
        ArtKind::Hero => &[KeyImageSpec {
            type_: "DieselGameBox",
            query: None,
            width: 1920,
            height: 1080,
        }],
        ArtKind::Logo => &[KeyImageSpec {
            type_: "DieselGameBoxLogo",
            query: None,
            width: 1920,
            height: 1080,
        }],
        _ => &[],
    }
}

/// One of an item's `keyImages`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicKeyImage {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// One of an item's `releaseInfo` entries.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicReleaseInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EpicCatalogItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_images: Option<Vec<EpicKeyImage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_info: Option<Vec<EpicReleaseInfo>>,
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

fn size_field(value: &Value, key: &str) -> Option<u32> {
    let n = value.get(key).and_then(Value::as_f64)?;
    if n.is_finite() && n >= 0.0 && n <= f64::from(u32::MAX) {
        Some(n as u32)
    } else {
        None
    }
}

impl EpicCatalogItem {
    /// A catalog item as the cache file holds it, read field by field: a field of another type than expected is
    /// left out, as the TS (which cast the parsed JSON unchecked) never looked at it. `None`: not an object.
    fn from_value(value: &Value) -> Option<EpicCatalogItem> {
        if !value.is_object() {
            return None;
        }
        let key_images = value
            .get("keyImages")
            .and_then(Value::as_array)
            .map(|images| {
                images
                    .iter()
                    .filter(|image| image.is_object())
                    .map(|image| EpicKeyImage {
                        type_: text_field(image, "type"),
                        url: text_field(image, "url"),
                        width: size_field(image, "width"),
                        height: size_field(image, "height"),
                    })
                    .collect()
            });
        let release_info = value
            .get("releaseInfo")
            .and_then(Value::as_array)
            .map(|releases| {
                releases
                    .iter()
                    .filter(|release| release.is_object())
                    .map(|release| EpicReleaseInfo {
                        app_id: text_field(release, "appId"),
                        platform: release.get("platform").and_then(Value::as_array).map(
                            |platforms| {
                                platforms
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_string)
                                    .collect()
                            },
                        ),
                    })
                    .collect()
            });
        Some(EpicCatalogItem {
            id: text_field(value, "id"),
            namespace: text_field(value, "namespace"),
            title: text_field(value, "title"),
            key_images,
            release_info,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct EpicCatalogOptions {
    /// Override the cache file (tests); default `%ProgramData%\Epic\EpicGamesLauncher\Data\Catalog\catcache.bin`.
    pub catcache_file: Option<PathBuf>,
    pub log: Option<Logger>,
}

pub fn default_catcache_file() -> PathBuf {
    known_folders()
        .program_data
        .join("Epic")
        .join("EpicGamesLauncher")
        .join("Data")
        .join("Catalog")
        .join("catcache.bin")
}

/// Node's `Buffer.from(text, 'base64')`: characters outside the alphabet are skipped, the URL-safe alphabet is
/// read too, the data ends at the first `=` and no padding is needed.
fn decode_base64_lenient(text: &str) -> Vec<u8> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::RequireNone)
            .with_decode_allow_trailing_bits(true),
    );
    let mut symbols: Vec<u8> = Vec::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'=' => break,
            b'-' => symbols.push(b'+'),
            b'_' => symbols.push(b'/'),
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => symbols.push(b),
            _ => {}
        }
    }
    // A single symbol left over carries less than a byte.
    if symbols.len() % 4 == 1 {
        symbols.pop();
    }
    LENIENT.decode(&symbols).unwrap_or_default()
}

fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Decode `catcache.bin` (base64 JSON array). Tolerates a BOM and a plain-JSON file. Exported for tests.
pub fn parse_catcache(raw: &[u8]) -> anyhow::Result<Vec<EpicCatalogItem>> {
    let utf8 = String::from_utf8_lossy(raw);
    let text = js_trim(strip_bom(&utf8));
    let json = if text.starts_with('[') {
        text.to_string()
    } else {
        String::from_utf8_lossy(&decode_base64_lenient(text)).into_owned()
    };
    let parsed: Value = serde_json::from_str(strip_bom(&json))?;
    // PORT-NOTE: an entry that is not an object (TS failed on it later, in indexCatalog, and so had no catalog at
    // all) is left out here.
    Ok(match parsed {
        Value::Array(items) => items
            .iter()
            .filter_map(EpicCatalogItem::from_value)
            .collect(),
        _ => Vec::new(),
    })
}

/// Index catalog items by lower-cased catalog item id and by every `releaseInfo[].appId`.
pub fn index_catalog(items: &[EpicCatalogItem]) -> HashMap<String, EpicCatalogItem> {
    let mut index: HashMap<String, EpicCatalogItem> = HashMap::new();
    for item in items {
        if item.key_images.as_ref().map_or(true, Vec::is_empty) {
            continue;
        }
        if let Some(id) = item.id.as_deref().filter(|id| !id.is_empty()) {
            index.insert(id.to_lowercase(), item.clone());
        }
        for release in item.release_info.iter().flatten() {
            let Some(app_id) = release
                .app_id
                .as_deref()
                .map(|app_id| js_trim(app_id).to_lowercase())
                .filter(|app_id| !app_id.is_empty())
            else {
                continue;
            };
            index.entry(app_id).or_insert_with(|| item.clone());
        }
    }
    index
}

/// Candidate URLs per kind from an item's `keyImages`, best first.
pub fn epic_candidates(item: &EpicCatalogItem, kinds: &[ArtKind]) -> ArtCandidates {
    let mut out = ArtCandidates::default();
    for &kind in kinds {
        let mut list: Vec<ArtCandidate> = Vec::new();
        for spec in key_images_of(kind) {
            let image = item.key_images.iter().flatten().find(|k| {
                k.type_.as_deref() == Some(spec.type_)
                    && k.url.as_deref().is_some_and(|u| !u.is_empty())
            });
            let Some(url) = image
                .and_then(|image| image.url.as_deref())
                .map(js_trim)
                .filter(|url| !url.is_empty() && is_http_url(url))
            else {
                continue;
            };
            let (width, height) = match spec.query {
                Some(_) => (spec.width, spec.height),
                None => (
                    image.and_then(|i| i.width).unwrap_or(spec.width),
                    image.and_then(|i| i.height).unwrap_or(spec.height),
                ),
            };
            list.push(ArtCandidate {
                kind,
                source: SOURCE_ID,
                path: None,
                url: Some(format!("{url}{}", spec.query.unwrap_or(""))),
                width: Some(width),
                height: Some(height),
                policy: None,
            });
        }
        if !list.is_empty() {
            out.insert(kind, list);
        }
    }
    out
}

/// The Epic catalog cache source (`createEpicCatalogSource(options)`).
pub struct EpicCatalogSource {
    log: Option<Logger>,
    file: PathBuf,
    /// The index, read once (TS `indexPromise`).
    index: tokio::sync::OnceCell<Arc<HashMap<String, EpicCatalogItem>>>,
}

pub fn create_epic_catalog_source(options: EpicCatalogOptions) -> EpicCatalogSource {
    EpicCatalogSource {
        log: options.log,
        file: options.catcache_file.unwrap_or_else(default_catcache_file),
        index: tokio::sync::OnceCell::new(),
    }
}

impl EpicCatalogSource {
    async fn read_index(&self) -> anyhow::Result<(usize, HashMap<String, EpicCatalogItem>)> {
        let items = parse_catcache(&tokio::fs::read(&self.file).await?)?;
        let map = index_catalog(&items);
        Ok((items.len(), map))
    }

    async fn index(&self) -> Arc<HashMap<String, EpicCatalogItem>> {
        self.index
            .get_or_init(|| async {
                let started = Instant::now();
                match self.read_index().await {
                    Ok((items, map)) => {
                        if let Some(log) = &self.log {
                            log.info(format!(
                                "epic-catalog: {items} catalog items, {} keys in {} ms",
                                map.len(),
                                (started.elapsed().as_secs_f64() * 1000.0).round()
                            ));
                        }
                        Arc::new(map)
                    }
                    Err(err) => {
                        if let Some(log) = &self.log {
                            log.debug(format!("epic-catalog: no catalog cache ({err})"));
                        }
                        Arc::new(HashMap::new())
                    }
                }
            })
            .await
            .clone()
    }
}

#[async_trait]
impl DirectArtSource for EpicCatalogSource {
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
        Some(id_of(&ids.epic_catalog_item_id).is_some() || id_of(&ids.epic_app_name).is_some())
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        let wanted: Vec<&ArtGame> = games
            .iter()
            .filter(|g| {
                id_of(&g.ids.epic_catalog_item_id).is_some()
                    || id_of(&g.ids.epic_app_name).is_some()
            })
            .collect();
        if wanted.is_empty() {
            return Ok(out);
        }
        let catalog = self.index().await;
        if catalog.is_empty() {
            return Ok(out);
        }
        for ArtGame { game, ids } in wanted {
            let item = id_of(&ids.epic_catalog_item_id)
                .and_then(|id| catalog.get(&id.to_lowercase()))
                .or_else(|| {
                    id_of(&ids.epic_app_name).and_then(|name| catalog.get(&name.to_lowercase()))
                });
            let Some(item) = item else {
                continue;
            };
            let result = epic_candidates(item, kinds);
            if !result.is_empty() {
                out.insert(game.id.clone(), result);
            }
        }
        Ok(out)
    }
}
