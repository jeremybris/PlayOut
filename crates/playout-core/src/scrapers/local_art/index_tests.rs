// Port of src/main/scrapers/local-art/index.test.ts.
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::types::{ArtKind, Game, Settings, SourceId};

use super::test_support::{game, settings};
use super::{create_local_art_registry, LocalArtRegistry, LocalArtRegistryDeps};
use crate::logger::Logger;
use crate::scrapers::types::{ArtCandidate, ArtCandidates, ArtIds, ArtSourceId, LocalArtSource};

#[derive(Default)]
struct Calls {
    index: usize,
    reset: usize,
    lookup: usize,
    kinds: Vec<Vec<ArtKind>>,
}

/// One candidate of the stub's answer: (kind, path).
type Answer = &'static [(ArtKind, &'static str)];

struct StubSource {
    id: ArtSourceId,
    available: bool,
    /// `None`: the lookup fails.
    answer: Option<Answer>,
    calls: Mutex<Calls>,
}

fn stub_source(id: ArtSourceId, available: bool, answer: Option<Answer>) -> Arc<StubSource> {
    Arc::new(StubSource {
        id,
        available,
        answer,
        calls: Mutex::default(),
    })
}

#[async_trait]
impl LocalArtSource for StubSource {
    fn id(&self) -> ArtSourceId {
        self.id.clone()
    }

    async fn is_available(&self, _settings: &Settings) -> anyhow::Result<bool> {
        Ok(self.available)
    }

    async fn index(&self, _settings: &Settings) -> anyhow::Result<()> {
        self.calls.lock().index += 1;
        Ok(())
    }

    fn reset(&self) {
        self.calls.lock().reset += 1;
    }

    async fn lookup(
        &self,
        _game: &Game,
        _ids: &ArtIds,
        kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        {
            let mut calls = self.calls.lock();
            calls.lookup += 1;
            calls.kinds.push(kinds.to_vec());
        }
        let Some(answer) = self.answer else {
            anyhow::bail!("boom");
        };
        let mut out = ArtCandidates::default();
        for (kind, path) in answer {
            out.insert(
                *kind,
                vec![ArtCandidate {
                    kind: *kind,
                    source: self.id.clone(),
                    path: Some(path.to_string()),
                    url: None,
                    width: None,
                    height: None,
                    policy: None,
                }],
            );
        }
        Ok(out)
    }
}

fn registry(settings: Settings, sources: &[&Arc<StubSource>]) -> LocalArtRegistry {
    create_local_art_registry(LocalArtRegistryDeps {
        settings: Arc::new(move || settings.clone()),
        log: Logger::silent(),
        sources: Some(
            sources
                .iter()
                .map(|s| Arc::clone(s) as Arc<dyn LocalArtSource>)
                .collect(),
        ),
    })
}

fn ids() -> ArtIds {
    ArtIds {
        steam_app_id: Some(1),
        ..Default::default()
    }
}

fn paths(found: &ArtCandidates, kind: ArtKind) -> Vec<Option<&str>> {
    found[&kind].iter().map(|c| c.path.as_deref()).collect()
}

#[tokio::test]
async fn takes_each_kind_from_the_first_source_that_has_it_and_skips_unavailable_sources() {
    let steam = stub_source(
        ArtSourceId::SteamCache,
        true,
        Some(&[(ArtKind::Cover, "a.jpg")]),
    );
    let galaxy = stub_source(
        ArtSourceId::GalaxyCache,
        true,
        Some(&[(ArtKind::Cover, "b.webp"), (ArtKind::Hero, "h.webp")]),
    );
    let esde = stub_source(
        ArtSourceId::EsdeMedia,
        false,
        Some(&[(ArtKind::Cover, "c.png")]),
    );
    let playnite = stub_source(
        ArtSourceId::PlayniteFiles,
        true,
        Some(&[(ArtKind::Cover, "d.png")]),
    );
    let registry = registry(settings(), &[&steam, &galaxy, &esde, &playnite]);
    let found = registry
        .lookup(
            &game(SourceId::Steam, "1"),
            &ids(),
            &[ArtKind::Cover, ArtKind::Hero],
        )
        .await
        .unwrap();
    assert_eq!(paths(&found, ArtKind::Cover), [Some("a.jpg")]);
    assert_eq!(paths(&found, ArtKind::Hero), [Some("h.webp")]);
    assert_eq!(galaxy.calls.lock().kinds, [vec![ArtKind::Hero]]);
    // Every kind was answered before Playnite's turn, so it is not asked at all.
    assert_eq!(playnite.calls.lock().lookup, 0);
    assert_eq!(esde.calls.lock().lookup, 0);
    assert_eq!(esde.calls.lock().index, 0);
    assert_eq!(steam.calls.lock().index, 1);
}

#[tokio::test]
async fn indexes_each_source_once_per_run_and_again_after_reset() {
    let steam = stub_source(ArtSourceId::SteamCache, true, Some(&[]));
    let registry = registry(settings(), &[&steam]);
    let game = game(SourceId::Steam, "1");
    let ids = ids();
    let (a, b) = tokio::join!(
        registry.lookup(&game, &ids, &[ArtKind::Cover]),
        registry.lookup(&game, &ids, &[ArtKind::Cover])
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(steam.calls.lock().index, 1);
    registry.reset();
    assert_eq!(steam.calls.lock().reset, 1);
    registry
        .lookup(&game, &ids, &[ArtKind::Cover])
        .await
        .unwrap();
    assert_eq!(steam.calls.lock().index, 2);
}

#[tokio::test]
async fn answers_nothing_when_scrapers_local_art_is_off() {
    let steam = stub_source(
        ArtSourceId::SteamCache,
        true,
        Some(&[(ArtKind::Cover, "a.jpg")]),
    );
    let mut settings = settings();
    settings.scrapers.local_art = false;
    let registry = registry(settings, &[&steam]);
    assert!(registry
        .lookup(&game(SourceId::Steam, "1"), &ids(), &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(steam.calls.lock().lookup, 0);
}

#[tokio::test]
async fn survives_a_source_that_throws() {
    let broken = stub_source(ArtSourceId::PlayniteFiles, true, None);
    let steam = stub_source(
        ArtSourceId::SteamCache,
        true,
        Some(&[(ArtKind::Cover, "a.jpg")]),
    );
    let registry = registry(settings(), &[&broken, &steam]);
    let found = registry
        .lookup(&game(SourceId::Steam, "1"), &ids(), &[ArtKind::Cover])
        .await
        .unwrap();
    assert_eq!(paths(&found, ArtKind::Cover), [Some("a.jpg")]);
}
