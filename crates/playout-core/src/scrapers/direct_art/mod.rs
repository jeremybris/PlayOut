// <generated-mods> (keep this block; module list is generated)
pub mod epic_catalog;
#[cfg(test)]
mod epic_catalog_tests;
pub mod gog_images;
#[cfg(test)]
mod gog_images_tests;
pub mod igdb_external;
#[cfg(test)]
mod igdb_external_tests;
#[cfg(test)]
mod index_tests;
pub mod steam_cdn;
#[cfg(test)]
mod steam_cdn_tests;
pub mod steamgriddb_platform;
#[cfg(test)]
mod steamgriddb_platform_tests;
pub mod xbox_catalog;
#[cfg(test)]
mod xbox_catalog_tests;
// </generated-mods>
#[cfg(test)]
mod test_support;

// Direct art registry (docs/ARCHITECTURE.md §4.6 "Art pipeline"): sources that turn ids into URLs without a
// search. The registry batches games per source (`batch_size`), skips sources whose credentials are missing and
// merges the per-kind candidates in source order: `steam-cdn`, `gog-images`, `epic-catalog`, `xbox-catalog`,
// `steamgriddb-platform`, `igdb-external`. Every request goes through `http.rs`; the SteamGridDB and IGDB
// sources take the scrapers' own limiters (`STEAM_GRID_DB_LIMITER`, `IGDB_LIMITER`) so a service never sees the
// lane's batches and the scraper's searches as two independent buckets.

use std::sync::Arc;

use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Settings};
use serde_json::Value;

use crate::logger::Logger;
use crate::scrapers::types::{ArtCandidates, ArtGame, DirectArtSource};

pub use self::epic_catalog::{
    create_epic_catalog_source, epic_candidates, index_catalog, parse_catcache, EpicCatalogOptions,
};
pub use self::gog_images::{
    create_gog_images_source, games_db_keys_of, gog_formatted_url, GogImagesOptions,
};
pub use self::igdb_external::{
    create_igdb_external_source, igdb_queries, IgdbExternalOptions, IgdbExternalSource,
    IGDB_EXTERNAL_BATCH,
};
pub use self::steam_cdn::{
    create_steam_cdn_source, steam_cdn_url, steam_cover_fallbacks, STEAM_CDN,
};
pub use self::steamgriddb_platform::{
    create_steam_grid_db_platform_source, sgdb_keys_of, split_response, SteamGridDbPlatformOptions,
    SteamGridDbPlatformSource, SGDB_PLATFORM_BATCH,
};
pub use self::xbox_catalog::{
    create_xbox_catalog_source, xbox_candidates, XboxCatalogOptions, XBOX_CATALOG_BATCH,
};

// ---------------------------------------------------------------------------
// What the sources share
// ---------------------------------------------------------------------------

/// A set, non-empty id.
fn id_of(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|id| !id.is_empty())
}

/// `/^https?:\/\//`
fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// JavaScript truthiness of a JSON value.
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `encodeURIComponent`: everything but `A-Z a-z 0-9 - _ . ! ~ * ' ( )` is percent-encoded as UTF-8.
fn encode_uri_component(text: &str) -> String {
    const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    percent_encoding::utf8_percent_encode(text, KEEP).to_string()
}

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

pub struct DirectArtRegistryDeps {
    pub log: Logger,
    /// Override the source list (tests); default = the six sources above in lane order.
    pub sources: Option<Vec<Arc<dyn DirectArtSource>>>,
}

pub struct DirectArtRegistry {
    log: Logger,
    pub sources: Vec<Arc<dyn DirectArtSource>>,
}

/// The two sources that share a scraper's token bucket, as [`default_direct_art_sources`] wires them.
///
/// PORT-NOTE: apart from the list so a test can see their limiters, which the source trait does not show.
fn scraper_limited_sources(log: &Logger) -> (SteamGridDbPlatformSource, IgdbExternalSource) {
    (
        create_steam_grid_db_platform_source(SteamGridDbPlatformOptions {
            log: Some(log.clone()),
            ..Default::default()
        }),
        create_igdb_external_source(IgdbExternalOptions {
            log: Some(log.clone()),
            ..Default::default()
        }),
    )
}

pub fn default_direct_art_sources(log: &Logger) -> Vec<Arc<dyn DirectArtSource>> {
    let (steam_grid_db_platform, igdb_external) = scraper_limited_sources(log);
    vec![
        Arc::new(create_steam_cdn_source()),
        Arc::new(create_gog_images_source(GogImagesOptions {
            log: Some(log.clone()),
            ..Default::default()
        })),
        Arc::new(create_epic_catalog_source(EpicCatalogOptions {
            log: Some(log.clone()),
            ..Default::default()
        })),
        Arc::new(create_xbox_catalog_source(XboxCatalogOptions {
            log: Some(log.clone()),
            ..Default::default()
        })),
        Arc::new(steam_grid_db_platform),
        Arc::new(igdb_external),
    ]
}

/// The options of [`create_direct_art_sources`].
pub struct CreateDirectArtSourcesOptions {
    pub log: Logger,
}

/// The six sources in lane order, as `metadata_service.rs` wires them into the cover lane.
pub fn create_direct_art_sources(
    deps: CreateDirectArtSourcesOptions,
) -> Vec<Arc<dyn DirectArtSource>> {
    default_direct_art_sources(&deps.log)
}

pub fn create_direct_art_registry(deps: DirectArtRegistryDeps) -> DirectArtRegistry {
    let DirectArtRegistryDeps { log, sources } = deps;
    let sources = sources.unwrap_or_else(|| default_direct_art_sources(&log));
    DirectArtRegistry { log, sources }
}

impl DirectArtRegistry {
    /// Candidate URLs per game and kind from every configured source, best first (source order, then the source's
    /// own order). Games with no usable id are absent. Batches larger than a source's `batch_size` are split.
    pub async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        settings: &Settings,
    ) -> IndexMap<String, ArtCandidates> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        if games.is_empty() || kinds.is_empty() {
            return out;
        }
        for source in &self.sources {
            if !source.is_configured(settings) {
                continue;
            }
            for batch in games.chunks(source.batch_size().max(1)) {
                let found = match source.candidates(batch, kinds, settings).await {
                    Ok(found) => found,
                    Err(err) => {
                        self.log.warn(format!(
                            "direct-art: {} failed for {} games: {err}",
                            source.id().as_str(),
                            batch.len()
                        ));
                        continue;
                    }
                };
                for (game_id, result) in found {
                    let merged = out.entry(game_id).or_default();
                    for kind in kinds {
                        if let Some(list) = result.get(kind).filter(|list| !list.is_empty()) {
                            merged
                                .entry(*kind)
                                .or_default()
                                .extend(list.iter().cloned());
                        }
                    }
                }
            }
        }
        out
    }
}
