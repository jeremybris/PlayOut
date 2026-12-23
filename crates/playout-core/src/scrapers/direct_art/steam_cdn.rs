// Steam CDN art by appid (docs/ARCHITECTURE.md §4.6 "Art pipeline", research §5.2 and §13.7): pure URL templates,
// no request to build them. `library_600x900_2x.jpg` (600x900) exists for ~92 % of appids; the rest fall through to
// `library_600x900.jpg` (300x450, accepted as `small`) before the lane moves on. CDN hosts need no limiter.

use std::sync::LazyLock;

use async_trait::async_trait;
use indexmap::IndexMap;
use playout_shared::types::{ArtKind, Settings};
use regex::Regex;

use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};

pub const STEAM_CDN: &str = "https://cdn.cloudflare.steamstatic.com/steam/apps";

const SOURCE_ID: ArtSourceId = ArtSourceId::SteamCdn;

struct CdnFile {
    name: &'static str,
    width: u32,
    height: u32,
}

/// File names per kind on the CDN, best first.
fn files_of(kind: ArtKind) -> Option<&'static [CdnFile]> {
    match kind {
        ArtKind::Cover => Some(&[
            CdnFile {
                name: "library_600x900_2x.jpg",
                width: 600,
                height: 900,
            },
            CdnFile {
                name: "library_600x900.jpg",
                width: 300,
                height: 450,
            },
        ]),
        ArtKind::Hero => Some(&[CdnFile {
            name: "library_hero.jpg",
            width: 1920,
            height: 620,
        }]),
        ArtKind::Logo => Some(&[CdnFile {
            name: "logo.png",
            width: 640,
            height: 360,
        }]),
        _ => None,
    }
}

pub fn steam_cdn_url(app_id: i64, file: &str) -> String {
    format!("{STEAM_CDN}/{app_id}/{file}")
}

static COVER_2X: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(https?://[^/]+/steam/apps/[0-9]+)/library_600x900_2x\.jpg(\?.*)?$")
        .expect("static regex")
});

/// The cover fallback chain for a Steam seed URL (`library_600x900_2x.jpg` 404 -> `library_600x900.jpg`), or [].
pub fn steam_cover_fallbacks(url: &str) -> Vec<String> {
    match COVER_2X.captures(url) {
        Some(found) => vec![format!("{}/library_600x900.jpg", &found[1])],
        None => Vec::new(),
    }
}

/// The Steam CDN source (`createSteamCdnSource()`).
#[derive(Debug, Clone, Default)]
pub struct SteamCdnSource;

pub fn create_steam_cdn_source() -> SteamCdnSource {
    SteamCdnSource
}

/// `ids.steamAppId` when it is set (0 is no app id).
fn steam_app_id(ids: &ArtIds) -> Option<i64> {
    ids.steam_app_id.filter(|id| *id != 0)
}

#[async_trait]
impl DirectArtSource for SteamCdnSource {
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
        Some(steam_app_id(ids).is_some())
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        let mut out: IndexMap<String, ArtCandidates> = IndexMap::new();
        for ArtGame { game, ids } in games {
            let Some(app_id) = steam_app_id(ids) else {
                continue;
            };
            let mut result = ArtCandidates::default();
            for &kind in kinds {
                let Some(files) = files_of(kind) else {
                    continue;
                };
                result.insert(
                    kind,
                    files
                        .iter()
                        .map(|f| ArtCandidate {
                            kind,
                            source: SOURCE_ID,
                            path: None,
                            url: Some(steam_cdn_url(app_id, f.name)),
                            width: Some(f.width),
                            height: Some(f.height),
                            policy: None,
                        })
                        .collect(),
                );
            }
            if !result.is_empty() {
                out.insert(game.id.clone(), result);
            }
        }
        Ok(out)
    }
}
