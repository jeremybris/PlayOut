use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Settings};

use super::test_support::{art_game, test_settings};
use super::{
    create_direct_art_registry, create_direct_art_sources, scraper_limited_sources,
    CreateDirectArtSourcesOptions, DirectArtRegistryDeps,
};
use crate::logger::Logger;
use crate::scrapers::igdb::IGDB_LIMITER;
use crate::scrapers::steamgriddb::STEAM_GRID_DB_LIMITER;
use crate::scrapers::types::{
    ArtCandidate, ArtCandidates, ArtGame, ArtIds, ArtSourceId, DirectArtSource,
};

type Answer = Box<dyn Fn(&str) -> anyhow::Result<Option<ArtCandidates>> + Send + Sync>;

struct StubSource {
    id: ArtSourceId,
    batch_size: usize,
    configured: bool,
    batches: Mutex<Vec<usize>>,
    answer: Answer,
}

#[async_trait]
impl DirectArtSource for StubSource {
    fn id(&self) -> ArtSourceId {
        self.id
    }

    fn batch_size(&self) -> usize {
        self.batch_size
    }

    fn is_configured(&self, _settings: &Settings) -> bool {
        self.configured
    }

    fn has_id_for(&self, _ids: &ArtIds) -> Option<bool> {
        Some(true)
    }

    async fn candidates(
        &self,
        games: &[ArtGame],
        _kinds: &[ArtKind],
        _settings: &Settings,
    ) -> anyhow::Result<IndexMap<String, ArtCandidates>> {
        self.batches.lock().push(games.len());
        let mut out = IndexMap::new();
        for g in games {
            if let Some(art) = (self.answer)(&g.game.id)? {
                out.insert(g.game.id.clone(), art);
            }
        }
        Ok(out)
    }
}

fn stub_source(
    id: ArtSourceId,
    batch_size: usize,
    configured: bool,
    answer: impl Fn(&str) -> anyhow::Result<Option<ArtCandidates>> + Send + Sync + 'static,
) -> Arc<StubSource> {
    Arc::new(StubSource {
        id,
        batch_size,
        configured,
        batches: Mutex::default(),
        answer: Box::new(answer),
    })
}

fn url(source: ArtSourceId, u: String) -> ArtCandidates {
    let mut art = ArtCandidates::default();
    art.insert(
        ArtKind::Cover,
        vec![ArtCandidate {
            kind: ArtKind::Cover,
            source,
            path: None,
            url: Some(u),
            width: None,
            height: None,
            policy: None,
        }],
    );
    art
}

fn steam(app_id: i64) -> ArtIds {
    ArtIds {
        steam_app_id: Some(app_id),
        ..Default::default()
    }
}

fn cover_urls(art: &ArtCandidates) -> Vec<&str> {
    art[&ArtKind::Cover]
        .iter()
        .map(|c| c.url.as_deref().unwrap())
        .collect()
}

fn sources() -> Vec<Arc<dyn DirectArtSource>> {
    create_direct_art_sources(CreateDirectArtSourcesOptions {
        log: Logger::silent(),
    })
}

#[tokio::test]
async fn splits_games_into_batches_per_source_and_merges_candidates_in_source_order() {
    let cdn = stub_source(ArtSourceId::SteamCdn, 1, true, |id| {
        Ok((id == "steam:1").then(|| url(ArtSourceId::SteamCdn, "cdn/1".into())))
    });
    let sgdb = stub_source(ArtSourceId::SteamgriddbPlatform, 2, true, |id| {
        Ok(Some(url(
            ArtSourceId::SteamgriddbPlatform,
            format!("sgdb/{id}"),
        )))
    });
    let igdb = stub_source(ArtSourceId::IgdbExternal, 500, false, |_| {
        Ok(Some(url(ArtSourceId::IgdbExternal, "never".into())))
    });
    let registry = create_direct_art_registry(DirectArtRegistryDeps {
        log: Logger::silent(),
        sources: Some(vec![cdn.clone(), sgdb.clone(), igdb.clone()]),
    });
    let games = [1, 2, 3].map(|id| art_game("steam", &id.to_string(), steam(id)));
    let found = registry
        .candidates(&games, &[ArtKind::Cover], &test_settings())
        .await;
    assert_eq!(*cdn.batches.lock(), [1, 1, 1]);
    assert_eq!(*sgdb.batches.lock(), [2, 1]);
    assert!(igdb.batches.lock().is_empty());
    assert_eq!(cover_urls(&found["steam:1"]), ["cdn/1", "sgdb/steam:1"]);
    assert_eq!(cover_urls(&found["steam:2"]), ["sgdb/steam:2"]);
}

#[tokio::test]
async fn survives_a_failing_source() {
    let broken = stub_source(ArtSourceId::XboxCatalog, 20, true, |_| {
        anyhow::bail!("boom")
    });
    let cdn = stub_source(ArtSourceId::SteamCdn, 1, true, |_| {
        Ok(Some(url(ArtSourceId::SteamCdn, "cdn".into())))
    });
    let registry = create_direct_art_registry(DirectArtRegistryDeps {
        log: Logger::silent(),
        sources: Some(vec![broken, cdn]),
    });
    let found = registry
        .candidates(
            &[art_game("steam", "1", steam(1))],
            &[ArtKind::Cover],
            &test_settings(),
        )
        .await;
    assert_eq!(cover_urls(&found["steam:1"])[0], "cdn");
}

#[test]
fn lists_the_six_sources_in_lane_order() {
    assert_eq!(
        sources().iter().map(|s| s.id()).collect::<Vec<_>>(),
        [
            ArtSourceId::SteamCdn,
            ArtSourceId::GogImages,
            ArtSourceId::EpicCatalog,
            ArtSourceId::XboxCatalog,
            ArtSourceId::SteamgriddbPlatform,
            ArtSourceId::IgdbExternal
        ]
    );
}

#[test]
fn shares_the_scrapers_limiters_so_a_service_never_sees_two_independent_buckets() {
    let (sgdb, igdb) = scraper_limited_sources(&Logger::silent());
    assert!(Arc::ptr_eq(&sgdb.limiter, &STEAM_GRID_DB_LIMITER));
    assert!(Arc::ptr_eq(&igdb.limiter, &IGDB_LIMITER));
}

#[test]
fn says_which_games_each_source_can_key_on() {
    let sources = sources();
    let has = |id: ArtSourceId, ids: ArtIds| {
        sources
            .iter()
            .find(|s| s.id() == id)
            .unwrap()
            .has_id_for(&ids)
            .unwrap()
    };
    let gog = || ArtIds {
        gog_product_id: Some("1".into()),
        ..Default::default()
    };
    let epic = |name: &str| ArtIds {
        epic_app_name: Some(name.into()),
        ..Default::default()
    };
    assert!(has(ArtSourceId::SteamCdn, steam(620)));
    assert!(!has(ArtSourceId::SteamCdn, gog()));
    assert!(has(ArtSourceId::GogImages, gog()));
    assert!(!has(ArtSourceId::GogImages, steam(620)));
    assert!(has(ArtSourceId::EpicCatalog, epic("Jasper")));
    assert!(has(
        ArtSourceId::XboxCatalog,
        ArtIds {
            xbox_store_id: Some("9NBLGGH4R315".into()),
            ..Default::default()
        }
    ));
    assert!(!has(ArtSourceId::XboxCatalog, steam(620)));
    assert!(has(ArtSourceId::SteamgriddbPlatform, steam(620)));
    assert!(!has(ArtSourceId::SteamgriddbPlatform, gog()));
    assert!(has(
        ArtSourceId::IgdbExternal,
        ArtIds {
            igdb_id: Some("1020".into()),
            ..Default::default()
        }
    ));
    assert!(!has(ArtSourceId::IgdbExternal, epic("x")));
}
