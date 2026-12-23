// metadata-service.test.ts: describe('cover lane and full lane') and describe('cover lane: review fixes').
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, ArtProgress, ArtProgressStage, Game, GameMetadataStatus, LibraryChangedReason,
    MediaKind, PlayOutEvent, PlayOutEventName, ScraperId, SourceId,
};
use serde_json::{json, Map, Value};

use super::support::*;
use super::{HADES, PORTAL};
use crate::scrapers::cover_lane::LocalArtLookup;
use crate::scrapers::test_helpers::jpeg_bytes;
use crate::scrapers::types::{
    ArtCandidates, ArtIds, ArtSeed, ArtSourceId, EnqueueOptions, MediaPolicy,
};

fn seeds(seeds: Vec<ArtSeed>) -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        seeds: Some(seeds),
        ..Default::default()
    })
}

fn seeds_cover_only(seeds: Vec<ArtSeed>) -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        seeds: Some(seeds),
        cover_only: Some(true),
        ..Default::default()
    })
}

fn with_cache(cache: &Arc<FakeImageCache>) -> Extras {
    Extras {
        image_cache: Some(Arc::clone(cache)),
        ..Default::default()
    }
}

fn all_done(h: &Harness) -> bool {
    h.library
        .games()
        .iter()
        .all(|g| g.metadata_status == GameMetadataStatus::Done)
}

/// A scraper that finds text only.
fn text_steam() -> FakeScraper {
    FakeScraper::new(ScraperId::Steam).gives(json!({ "metadata": { "description": "d" } }))
}

/// A scraper that finds text and a cover.
fn cover_steam() -> FakeScraper {
    FakeScraper::new(ScraperId::Steam).gives(json!({
        "metadata": { "description": "d" },
        "media": { "cover": "https://steam/cover.jpg" }
    }))
}

// describe('cover lane and full lane')

#[tokio::test]
async fn lands_seeds_and_local_cache_covers_before_the_first_text_scrape_batching_the_library_writes(
) {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[scanned(json!({})), steam_scan(440, "Team Fortress 2")],
    );
    h.scan(SourceId::Epic, &[epic_game()]);
    // Steam's own covers are JPEG (a PNG one in the cache is the client's drawn stand-in).
    let tf2_cover = h.dir().join("librarycache/440/library_600x900.jpg");
    write_file(&tf2_cover, &jpeg_bytes(600, 900)).await;
    let hades_cover = write_png(
        h.dir().join("galaxy/hades_glx_vertical_cover.webp"),
        342,
        482,
    )
    .await;
    let steam = FakeScraper::new(ScraperId::Steam)
        .delay(20)
        .gives(json!({
            "metadata": { "description": "d" },
            "media": { "cover": "https://steam/cover.jpg", "hero": "https://steam/hero.jpg" }
        }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .gives(json!({
            "metadata": { "description": "d" },
            "media": { "cover": "https://igdb/cover.jpg" }
        }))
        .arc();
    let cache = FakeImageCache::new();
    let local_art = FakeLocalArt::new(vec![(
        HADES,
        art_path(
            ArtKind::Cover,
            ArtSourceId::GalaxyCache,
            &hades_cover,
            Some((342, 482)),
        ),
    )]);
    let text_searches = {
        let (steam, igdb) = (Arc::clone(&steam), Arc::clone(&igdb));
        Arc::new(move || steam.searches() + igdb.searches())
    };
    // library:changed events of the cover-lane phase (before any scraper was asked for text).
    let cover_phase_events: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let (phase, searches) = (Arc::clone(&cover_phase_events), Arc::clone(&text_searches));
    let _ = h.events.on(PlayOutEventName::LibraryChanged, move |event| {
        if let PlayOutEvent::LibraryChanged(p) = event {
            if p.reason == LibraryChangedReason::Metadata && searches() == 0 {
                phase.lock().push(p.game_ids.clone().unwrap_or_default());
            }
        }
    });
    let covers_at_first_search: Arc<Mutex<Option<usize>>> = Arc::default();
    let (seen, library) = (Arc::clone(&covers_at_first_search), Arc::clone(&h.library));
    let _ = h.events.on(PlayOutEventName::MetadataProgress, move |_| {
        if seen.lock().is_none() && text_searches() > 0 {
            let covers = library
                .games()
                .iter()
                .filter(|g| g.media.cover.is_some())
                .count();
            *seen.lock() = Some(covers);
        }
    });
    h.no_hltb(&[ScraperId::Steam, ScraperId::Igdb]);
    let svc = h.create(
        &[&steam, &igdb],
        Extras {
            image_cache: Some(cache.clone()),
            local_art: Some(local_art.clone()),
            ..Default::default()
        },
    );
    let three = [PORTAL, "steam:440", HADES];
    svc.enqueue(
        &ids(&three),
        seeds(vec![
            seed_url(
                PORTAL,
                ArtKind::Cover,
                "https://cdn/620/library_600x900_2x.jpg",
            ),
            seed_url(PORTAL, ArtKind::Hero, "https://cdn/620/library_hero.jpg"),
            seed_path("steam:440", ArtKind::Cover, &tf2_cover),
        ]),
    );
    assert_match(
        &h.progress.lock()[0],
        json!({
            "status": "pending",
            "lane": "cover",
            "queued": 3,
            "coverLane": 3,
            "fullLane": 3,
            "done": 0
        }),
    );
    for id in three {
        assert_eq!(h.status(id), GameMetadataStatus::Pending, "{id}");
    }
    h.until_drained().await;
    // Every cover was in the library before any scraper was asked for text.
    assert_eq!(*covers_at_first_search.lock(), Some(3));
    assert_same(
        &h.game(PORTAL).media,
        json!({
            "cover": "media://cache/steam_620/cover.jpg?v=1",
            "hero": "media://cache/steam_620/hero.jpg?v=1"
        }),
    );
    assert_eq!(
        h.cover("steam:440").as_deref(),
        Some("media://cache/steam_440/cover.png?v=local")
    );
    assert_eq!(
        h.cover(HADES).as_deref(),
        Some("media://cache/epic_hades/cover.png?v=local")
    );
    assert_match(
        &h.game(PORTAL).metadata.sources,
        json!({ "art:cover": "store-import", "art:hero": "store-import" }),
    );
    assert_eq!(
        h.source("steam:440", "art:cover").as_deref(),
        Some("steam-cache")
    );
    assert_eq!(
        h.source(HADES, "art:cover").as_deref(),
        Some("galaxy-cache")
    );
    // The local stage asked the registry for the two games without a path seed (Portal 2's URL seed is network
    // work, so the local caches are tried first) and not for TF2; the full lane asks again for the other kinds.
    // The registry was reset once the lanes drained.
    assert_eq!(
        sorted(local_art.lookups.lock()[..2].to_vec()),
        [HADES, PORTAL]
    );
    assert_eq!(local_art.resets(), 1);
    // The full lane never downloaded a cover again: the seed URL is the only cover download.
    assert_eq!(
        cache.urls_where(|i| i.url.contains("cover") || i.url.contains("600x900")),
        ["https://cdn/620/library_600x900_2x.jpg"]
    );
    // Batched: the status batch plus at most two flushes carried the three covers and the hero (four images).
    let events = cover_phase_events.lock().clone();
    assert!(events.len() <= 3, "{events:?}");
    assert!(events.iter().flatten().any(|id| id == HADES), "{events:?}");
    assert!(all_done(&h));
    assert_match(
        &h.last_progress(),
        json!({ "queued": 0, "coverLane": 0, "fullLane": 0, "done": 3, "remaining": 0 }),
    );
}

#[tokio::test]
async fn runs_only_the_seed_step_for_a_done_game_and_covers_only_neither_the_network_nor_the_full_lane(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    // Its last cover-less run was a moment ago (a cover-less done game without the marker would get an art-only run).
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "metadata": { "coverMissing": { "at": iso_ago(0), "count": 1 } }
        }),
    );
    let steam = cover_steam().arc();
    let direct = FakeDirect::new(
        ArtSourceId::SteamCdn,
        json!({ (HADES): { "cover": ["https://cdn/hades.jpg"] } }),
        1,
    );
    let hades_cover = write_png(h.dir().join("local/hades.png"), 600, 900).await;
    let local_art = FakeLocalArt::new(vec![(
        HADES,
        art_path(
            ArtKind::Cover,
            ArtSourceId::PlayniteFiles,
            &hades_cover,
            None,
        ),
    )]);
    let cache = FakeImageCache::new();
    let svc = h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache),
            local_art: Some(local_art.clone()),
            direct_sources: vec![direct.clone()],
            ..Default::default()
        },
    );
    svc.enqueue(
        &[],
        seeds(vec![seed_url(
            PORTAL,
            ArtKind::Cover,
            "https://cdn/620.jpg",
        )]),
    );
    h.until_drained().await;
    assert_eq!(
        h.cover(PORTAL).as_deref(),
        Some("media://cache/steam_620/cover.jpg?v=1")
    );
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
    assert_eq!(steam.searches(), 0);
    assert!(local_art.lookups.lock().is_empty());

    h.clear_progress();
    svc.enqueue(
        &ids(&[HADES]),
        Some(EnqueueOptions {
            cover_only: Some(true),
            ..Default::default()
        }),
    );
    h.until_drained().await;
    assert_eq!(
        h.cover(HADES).as_deref(),
        Some("media://cache/epic_hades/cover.png?v=local")
    );
    assert_eq!(h.status(HADES), GameMetadataStatus::None);
    assert!(direct.batches.lock().is_empty());
    assert_eq!(steam.searches(), 0);
    assert_match(
        &h.progress.lock()[0],
        json!({ "coverLane": 1, "fullLane": 0 }),
    );
}

#[tokio::test]
async fn tries_direct_urls_best_first_falls_through_a_404_to_the_next_source_and_batches_batch_sources(
) {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[
            scanned(json!({})),
            steam_scan(440, "TF2"),
            steam_scan(570, "Dota"),
        ],
    );
    let cdn = FakeDirect::new(
        ArtSourceId::SteamCdn,
        json!({
            "steam:620": { "cover": ["https://cdn/620_2x.jpg", "https://cdn/620.jpg"] },
            "steam:440": { "cover": ["https://cdn/440_2x.jpg"] },
            "steam:570": { "cover": ["https://cdn/570_2x.jpg"] }
        }),
        1,
    );
    let sgdb = FakeDirect::new(
        ArtSourceId::SteamgriddbPlatform,
        json!({
            "steam:440": { "cover": ["https://sgdb/440.png"] },
            "steam:570": { "cover": ["https://sgdb/570.png"] }
        }),
        2,
    );
    let cache = FakeImageCache::failing(|url| url.ends_with("_2x.jpg"));
    let steam = cover_steam().arc();
    h.no_hltb(&[ScraperId::Steam]);
    h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache.clone()),
            direct_sources: vec![cdn.clone(), sgdb.clone()],
            ..Default::default()
        },
    )
    .enqueue(&ids(&[PORTAL, "steam:440", "steam:570"]), None);
    h.until_drained().await;
    assert_eq!(h.source(PORTAL, "art:cover").as_deref(), Some("steam-cdn"));
    for id in ["steam:440", "steam:570"] {
        assert_eq!(
            h.source(id, "art:cover").as_deref(),
            Some("steamgriddb-platform"),
            "{id}"
        );
    }
    // Template source: one call per game; batch source: the two misses went out in one request. (The later
    // batches are the full lane asking for hero / logo / icon.)
    assert_eq!(
        cdn.batches.lock()[..3],
        [ids(&[PORTAL]), ids(&["steam:440"]), ids(&["steam:570"])]
    );
    assert_eq!(sgdb.batches.lock()[0], ["steam:440", "steam:570"]);
    assert_eq!(
        sorted(cache.urls()),
        [
            "https://cdn/440_2x.jpg",
            "https://cdn/570_2x.jpg",
            "https://cdn/620.jpg",
            "https://cdn/620_2x.jpg",
            "https://sgdb/440.png",
            "https://sgdb/570.png"
        ]
    );
    assert!(all_done(&h));
}

#[tokio::test]
async fn searches_steamgriddb_in_the_cover_lane_only_for_games_without_a_store_id_and_reuses_the_result(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .gives(json!({
            "metadata": { "sources": { "steamgriddb": "1" } },
            "media": { "cover": "https://sgdb/cover.png", "hero": "https://sgdb/hero.png" }
        }))
        .arc();
    let covered_when_text_started: Arc<Mutex<Vec<String>>> = Arc::default();
    let (covered, library) = (
        Arc::clone(&covered_when_text_started),
        Arc::clone(&h.library),
    );
    let steam = cover_steam()
        .delay(20)
        .candidates(move |game, _| {
            let mut covered = covered.lock();
            if covered.is_empty() {
                covered.extend(
                    library
                        .games()
                        .into_iter()
                        .filter(|g| g.media.cover.is_some())
                        .map(|g| g.id),
                );
            }
            vec![found(ScraperId::Steam, &game.external_id, &game.title)]
        })
        .arc();
    let cache = FakeImageCache::new();
    h.sgdb_on(&[ScraperId::Steamgriddb, ScraperId::Steam]);
    h.create(&[&steam, &sgdb], with_cache(&cache))
        .enqueue(&ids(&[PORTAL, HADES]), None);
    h.until_drained().await;
    // Hades (no store id) got its cover from the cover lane's SteamGridDB search; Portal 2 (a Steam appid, but no
    // direct source in this test) waited for the full lane, where SteamGridDB is first in artPriority.
    assert_eq!(h.source(HADES, "art:cover").as_deref(), Some("steamgriddb"));
    assert_eq!(*covered_when_text_started.lock(), [HADES]);
    assert_eq!((sgdb.searches(), sgdb.fetches()), (2, 2));
    assert_eq!(
        cache.urls_where(|i| i.game_id == HADES),
        ["https://sgdb/cover.png", "https://sgdb/hero.png"]
    );
}

#[tokio::test]
async fn marks_a_300x450_fallback_cover_as_small_and_lets_the_full_lane_upgrade_it() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let cdn = FakeDirect::new(
        ArtSourceId::SteamCdn,
        json!({
            "steam:620": {
                "cover": [
                    "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg",
                    "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900.jpg"
                ]
            }
        }),
        1,
    );
    // The seed's _2x 404s (an older app without one); the CDN source's _2x is a different host and works.
    const SEED: &str = "https://cdn/steam/apps/620/library_600x900_2x.jpg";
    let cache = FakeImageCache::failing(|url| url == SEED);
    let steam = text_steam().arc();
    h.no_hltb(&[]);
    h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache.clone()),
            direct_sources: vec![cdn],
            ..Default::default()
        },
    )
    .enqueue(
        &ids(&[PORTAL]),
        seeds(vec![seed_url(PORTAL, ArtKind::Cover, SEED)]),
    );
    h.until_drained().await;
    assert_eq!(
        cache.urls(),
        [
            SEED,
            "https://cdn/steam/apps/620/library_600x900.jpg",
            "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg"
        ]
    );
    assert_eq!(h.source(PORTAL, "art:cover").as_deref(), Some("steam-cdn"));
    assert_eq!(h.source(PORTAL, "art:cover:quality"), None);
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
}

/// Hades's cover once the latch is open; every lookup takes 40 ms.
struct HadesArt {
    igdb_asked: Latch,
    cover: PathBuf,
    lookups: AtomicUsize,
}

#[async_trait]
impl LocalArtLookup for HadesArt {
    async fn lookup(
        &self,
        game: &Game,
        _ids: &ArtIds,
        _kinds: &[ArtKind],
    ) -> anyhow::Result<ArtCandidates> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if game.id == HADES {
            self.igdb_asked.passed().await;
        }
        sleep_ms(40).await;
        Ok(if game.id == HADES {
            let cover = art_path(ArtKind::Cover, ArtSourceId::GalaxyCache, &self.cover, None);
            ArtCandidates::from([(ArtKind::Cover, vec![cover])])
        } else {
            ArtCandidates::new()
        })
    }

    fn reset(&self) {}
}

#[tokio::test]
async fn pauses_the_full_lane_while_a_new_enqueue_fills_the_cover_lane() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[scanned(json!({})), steam_scan(440, "TF2")],
    );
    h.scan(SourceId::Epic, &[epic_game()]);
    // The order below is held by gates, not by timers: on a busy PC a late poll could otherwise let Portal 2
    // finish before the second enqueue, or Hades's cover land before Portal 2's text chain asked IGDB.
    // Portal 2's Steam search waits until the second batch is queued...
    let portal_searching = Arc::new(AtomicBool::new(false));
    let portal_held = Latch::new();
    let (searching, held) = (Arc::clone(&portal_searching), portal_held.clone());
    let steam = text_steam()
        .delay(30)
        .before_search(move |game| {
            if game.id == PORTAL {
                searching.store(true, Ordering::SeqCst);
                held.passed()
            } else {
                async {}.boxed()
            }
        })
        .arc();
    // ...and Hades's local cover waits until Portal 2 (the game already in flight) has asked IGDB.
    let igdb_asked = Latch::new();
    // What the library showed for Hades each time IGDB was asked for text.
    let hades_cover_at_search: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let (seen, asked, library) = (
        Arc::clone(&hades_cover_at_search),
        igdb_asked.clone(),
        Arc::clone(&h.library),
    );
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .candidates(move |game, _| {
            let cover = library.get_game(HADES).and_then(|g| g.media.cover);
            seen.lock().push(cover);
            asked.open();
            vec![found(ScraperId::Igdb, &game.external_id, &game.title)]
        })
        .gives(json!({ "metadata": { "description": "i" } }))
        .arc();
    let local_art = Arc::new(HadesArt {
        igdb_asked,
        cover: write_png(h.dir().join("local/hades.png"), 600, 900).await,
        lookups: AtomicUsize::new(0),
    });
    h.no_hltb(&[]);
    let svc = h.create(
        &[&steam, &igdb],
        Extras {
            local_art: Some(local_art.clone()),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL]), None);
    h.until(|| portal_searching.load(Ordering::SeqCst)).await;
    svc.enqueue(&ids(&["steam:440", HADES]), None);
    portal_held.open();
    h.until_drained().await;
    // Portal 2's text chain (already in flight) asked IGDB while Hades had no cover; TF2 and Hades reached the
    // text chain only after the second enqueue's cover lane had landed Hades's cover.
    let landed = Some("media://cache/epic_hades/cover.png?v=local".to_string());
    assert_eq!(
        *hades_cover_at_search.lock(),
        [None, landed.clone(), landed]
    );
    // Three cover-lane lookups and three full-lane ones (hero / logo / icon).
    assert_eq!(local_art.lookups.load(Ordering::SeqCst), 6);
    assert!(all_done(&h));
    assert_match(&h.last_progress(), json!({ "queued": 0, "done": 3 }));
}

#[tokio::test]
async fn reports_the_art_downloads_for_the_bottom_bar_the_covers_then_the_remaining_art_then_idle()
{
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[scanned(json!({})), steam_scan(440, "TF2")],
    );
    h.scan(SourceId::Epic, &[epic_game()]);
    let steam = FakeScraper::new(ScraperId::Steam)
        .delay(20)
        .gives(json!({
            "metadata": { "description": "d" },
            "media": { "cover": "https://steam/cover.jpg", "hero": "https://steam/hero.jpg" }
        }))
        .arc();
    let art: Arc<Mutex<Vec<ArtProgress>>> = Arc::default();
    let seen = Arc::clone(&art);
    let _ = h.events.on(PlayOutEventName::ArtProgress, move |event| {
        if let PlayOutEvent::ArtProgress(p) = event {
            seen.lock().push(p.clone());
        }
    });
    h.no_hltb(&[ScraperId::Steam]);
    // Every change reported (no 250 ms window), so the art stage shows however fast the stub scrapers are.
    let svc = h.create(
        &[&steam],
        Extras {
            art_progress_interval_ms: Some(0),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL, "steam:440", HADES]), None);
    // The bar appears with the queue, before any game is through.
    assert_same(
        &art.lock()[0],
        json!({ "stage": "cover", "done": 0, "total": 3 }),
    );
    h.until_drained().await;
    h.until(|| art.lock().last().is_some_and(|p| p.total == 0))
        .await;
    let art = art.lock().clone();
    assert_same(
        art.last().expect("reports"),
        json!({ "stage": "cover", "done": 0, "total": 0 }),
    );
    // Covers first, then the full lane's art; counts never run past their totals.
    let stages: Vec<ArtProgressStage> = art
        .iter()
        .filter(|p| p.total > 0)
        .map(|p| p.stage)
        .collect();
    let first_art = stages.iter().position(|s| *s == ArtProgressStage::Art);
    let last_cover = stages.iter().rposition(|s| *s == ArtProgressStage::Cover);
    assert!(first_art.is_some());
    assert!(first_art > last_cover, "{stages:?}");
    assert!(art.iter().all(|p| p.done <= p.total), "{art:?}");
    assert!(
        art.iter().filter(|p| p.total > 0).all(|p| p.total == 3),
        "{art:?}"
    );
}

// describe('cover lane: review fixes')

/// N installed Steam games 10001..1000N.
fn steam_library(h: &Harness, n: i64) -> Vec<String> {
    let games: Vec<_> = (0..n)
        .map(|i| steam_scan(10001 + i, &format!("Game {i}")))
        .collect();
    h.scan(SourceId::Steam, &games)
}

/// `{ [id]: row(id) }`.
fn urls_of(ids: &[String], row: impl Fn(&str) -> Value) -> Value {
    Value::Object(
        ids.iter()
            .map(|id| (id.clone(), row(id)))
            .collect::<Map<_, _>>(),
    )
}

fn no_cover_recorded_missing(h: &Harness) -> bool {
    h.library
        .games()
        .iter()
        .all(|g| h.source(&g.id, "art:cover:missing").is_none())
}

#[tokio::test]
async fn asks_steamgriddb_for_the_grid_only_in_the_cover_lane_and_completes_the_memo_for_the_full_lane(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Rom, &[rom_game()]);
    let rom_id = h.library.games()[0].id.clone();
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .gives(json!({
            "metadata": { "sources": { "steamgriddb": "7" } },
            "media": { "cover": "https://sgdb/cover.png", "hero": "https://sgdb/hero.png" }
        }))
        .arc();
    let cache = FakeImageCache::new();
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    h.create(&[&sgdb], with_cache(&cache))
        .enqueue(&ids(&[&rom_id]), None);
    h.until_drained().await;
    // One search; the lane's fetch asked for the cover, the full lane's for what was still missing.
    assert_eq!(sgdb.searches(), 1);
    assert_eq!(
        sgdb.calls.lock().kinds,
        [
            Some(vec![ArtKind::Cover]),
            Some(vec![ArtKind::Hero, ArtKind::Logo, ArtKind::Icon])
        ]
    );
    assert_eq!(sgdb.fetched_ids(), ["steamgriddb-1", "steamgriddb-1"]);
    assert_eq!(
        cache.urls(),
        ["https://sgdb/cover.png", "https://sgdb/hero.png"]
    );
    assert_match(
        &h.game(&rom_id).metadata.sources,
        json!({
            "steamgriddb": "7",
            "art:cover": "steamgriddb",
            "art:hero": "steamgriddb"
        }),
    );
}

#[tokio::test]
async fn fills_a_batch_source_from_the_queue_behind_the_game_in_hand_and_skips_sources_with_no_id_for_it(
) {
    let h = Harness::new().await;
    let games = steam_library(&h, 20);
    let urls = urls_of(&games, |id| {
        json!({
            "cover": [format!("https://sgdb/{id}/cover.png")],
            "hero": [format!("https://sgdb/{id}/hero.png")],
            "logo": [format!("https://sgdb/{id}/logo.png")],
            "icon": [format!("https://sgdb/{id}/icon.png")]
        })
    });
    let sgdb = FakeDirect::new(ArtSourceId::SteamgriddbPlatform, urls.clone(), 50);
    let xbox = FakeDirect::with_ids(
        ArtSourceId::XboxCatalog,
        urls,
        20,
        Some(|ids| {
            ids.xbox_store_id
                .as_deref()
                .is_some_and(|id| !id.is_empty())
        }),
    );
    let steam = text_steam().arc();
    h.no_hltb(&[]);
    h.create(
        &[&steam],
        Extras {
            direct_sources: vec![xbox.clone(), sgdb.clone()],
            ..Default::default()
        },
    )
    .enqueue(&games, None);
    h.until_drained().await;
    assert!(h
        .library
        .games()
        .iter()
        .all(|g| g.media.cover.is_some() && g.media.hero.is_some() && g.media.icon.is_some()));
    // Cover lane: 16 games in flight joined the collector, the 4 queued behind them came along. Full lane: the
    // first game's hero / logo / icon batch carried the whole queue. No game ever waited in the Xbox collector.
    let sizes: Vec<usize> = sgdb.batches.lock().iter().map(Vec::len).collect();
    assert_eq!(sizes, [20, 20]);
    assert!(xbox.batches.lock().is_empty());
}

#[tokio::test]
async fn remembers_urls_that_answered_404_and_does_not_download_them_again_on_the_next_import() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let cache =
        FakeImageCache::failing(|url| url.contains("library_600x900") || url.contains("logo"));
    let import = || {
        vec![
            seed_url(
                PORTAL,
                ArtKind::Cover,
                "https://cdn/steam/apps/620/library_600x900_2x.jpg",
            ),
            seed_url(PORTAL, ArtKind::Hero, "https://cdn/steam/apps/620/hero.jpg"),
            seed_url(PORTAL, ArtKind::Logo, "https://cdn/steam/apps/620/logo.png"),
        ]
    };
    let svc = h.create(&[], with_cache(&cache));
    svc.enqueue(&[], seeds_cover_only(import()));
    h.until_drained().await;
    assert_same(
        &h.game(PORTAL).media,
        json!({ "hero": "media://cache/steam_620/hero.jpg?v=1" }),
    );
    assert_eq!(
        h.source(PORTAL, "art:cover:missing").as_deref(),
        Some("https://cdn/steam/apps/620/library_600x900_2x.jpg https://cdn/steam/apps/620/library_600x900.jpg")
    );
    assert_eq!(
        h.source(PORTAL, "art:logo:missing").as_deref(),
        Some("https://cdn/steam/apps/620/logo.png")
    );
    assert_eq!(cache.urls().len(), 4);

    // The next launch re-imports the owned list: the same seeds cost no request.
    h.clear_progress();
    svc.enqueue(&[], seeds_cover_only(import()));
    sleep_ms(60).await;
    assert_eq!(cache.urls().len(), 4);
    assert_eq!(h.progress_len(), 0);
    // Refresh retries them, and a landed cover clears the memo.
    let cache2 = FakeImageCache::new();
    let svc2 = h.create(&[], with_cache(&cache2));
    svc2.enqueue(
        &[],
        Some(EnqueueOptions {
            seeds: Some(import()),
            cover_only: Some(true),
            force: Some(true),
            ..Default::default()
        }),
    );
    h.until_drained().await;
    // Refresh re-lands every seed, the remembered misses included.
    assert_eq!(
        cache2.urls(),
        [
            "https://cdn/steam/apps/620/library_600x900_2x.jpg",
            "https://cdn/steam/apps/620/hero.jpg",
            "https://cdn/steam/apps/620/logo.png"
        ]
    );
    assert_eq!(h.source(PORTAL, "art:cover:missing"), None);
    assert_eq!(
        h.source(PORTAL, "art:cover").as_deref(),
        Some("store-import")
    );
}

#[tokio::test]
async fn leaves_a_custom_cover_alone_when_its_download_was_in_flight_while_the_user_chose_the_file()
{
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    const CUSTOM: &str = "media://cache/steam_620/custom-cover.png?v=1";
    let library = Arc::clone(&h.library);
    let cache = FakeImageCache::during(
        |_| false,
        move |url, _| {
            if url.contains("620") {
                update_user(
                    &library,
                    PORTAL,
                    json!({ "customMedia": { "cover": "C:\\art\\own.png" } }),
                );
                library.set_media(PORTAL, MediaKind::Cover, Some(CUSTOM));
            }
            async {}.boxed()
        },
    );
    let svc = h.create(&[], with_cache(&cache));
    svc.enqueue(
        &[],
        seeds_cover_only(vec![seed_url(
            PORTAL,
            ArtKind::Cover,
            "https://cdn/620.jpg",
        )]),
    );
    h.until_drained().await;
    assert_eq!(h.cover(PORTAL).as_deref(), Some(CUSTOM));
    assert_eq!(h.source(PORTAL, "art:cover"), None);
}

#[tokio::test]
async fn lands_cover_seeds_in_the_cover_lane_and_leaves_hero_logo_seeds_to_the_full_lane() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let order: Arc<Mutex<Vec<String>>> = Arc::default();
    let downloads = Arc::clone(&order);
    let cache = FakeImageCache::during(
        |_| false,
        move |url, _| {
            downloads.lock().push(url);
            async {}.boxed()
        },
    );
    let searches = Arc::clone(&order);
    let steam = text_steam()
        .candidates(move |game, _| {
            searches.lock().push("text".to_string());
            vec![found(ScraperId::Steam, &game.external_id, &game.title)]
        })
        .arc();
    h.no_hltb(&[]);
    h.create(&[&steam], with_cache(&cache)).enqueue(
        &ids(&[PORTAL]),
        seeds(vec![
            seed_url(PORTAL, ArtKind::Hero, "https://cdn/620/hero.jpg"),
            seed_url(PORTAL, ArtKind::Cover, "https://cdn/620/cover.jpg"),
        ]),
    );
    h.until_drained().await;
    assert_eq!(
        *order.lock(),
        [
            "https://cdn/620/cover.jpg",
            "text",
            "https://cdn/620/hero.jpg"
        ]
    );
    assert_same(
        &h.game(PORTAL).media,
        json!({
            "cover": "media://cache/steam_620/cover.jpg?v=1",
            "hero": "media://cache/steam_620/hero.jpg?v=1"
        }),
    );
    assert_eq!(
        h.source(PORTAL, "art:hero").as_deref(),
        Some("store-import")
    );
}

#[tokio::test]
async fn downloads_direct_urls_without_retries_and_gives_up_on_a_host_after_repeated_network_failures(
) {
    let h = Harness::new().await;
    let games = steam_library(&h, 24);
    let urls = urls_of(
        &games,
        |id| json!({ "cover": [format!("https://dead.cdn/{id}.jpg")] }),
    );
    let cdn = FakeDirect::new(ArtSourceId::SteamCdn, urls, 1);
    let cache = FakeImageCache::during(
        |_| true,
        |url, policy| {
            async move {
                if !url.starts_with("https://dead.cdn/") {
                    return;
                }
                sleep_ms(5).await;
                if let Some(failed) = policy.and_then(|p| p.on_network_error) {
                    failed(&url, None);
                }
            }
            .boxed()
        },
    );
    // A hook of its own makes the policy equal to itself only.
    let policy = MediaPolicy {
        retries: Some(1),
        on_network_error: Some(Arc::new(|_, _| {})),
        ..Default::default()
    };
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .gives(json!({ "media": { "cover": "https://sgdb/x.png" } }))
        .media_policy(policy.clone())
        .arc();
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    h.create(
        &[&sgdb],
        Extras {
            image_cache: Some(cache.clone()),
            direct_sources: vec![cdn],
            ..Default::default()
        },
    )
    .enqueue(&games, None);
    h.until_drained().await;
    let imports = cache.imports.lock().clone();
    let dead: Vec<&Import> = imports
        .iter()
        .filter(|i| i.url.starts_with("https://dead.cdn/"))
        .collect();
    // 8 consecutive failures trip the budget; the downloads that already held a slot (at most the 16 cover-lane
    // games in flight) still ran, every later candidate for the host (and the full lane's retry) was skipped.
    assert!((8..=16).contains(&dead.len()), "{}", dead.len());
    for import in dead {
        let policy = import.policy.as_ref().expect("a policy");
        assert_eq!((policy.retries, policy.timeout_ms), (Some(0), Some(10_000)));
    }
    // Scraper media keeps the scraper's own policy.
    let via_scraper = imports.iter().find(|i| i.url == "https://sgdb/x.png");
    assert_eq!(via_scraper.and_then(|i| i.policy.clone()), Some(policy));
    // Nothing was recorded as missing: a network failure says nothing about the URL.
    assert!(no_cover_recorded_missing(&h));
}

#[tokio::test]
async fn neither_budgets_the_host_nor_records_the_url_for_a_403_which_can_mean_an_absent_file() {
    let h = Harness::new().await;
    let games = steam_library(&h, 24);
    let url_of = |id: &str| format!("https://forbidden.cdn/{id}.jpg");
    let urls = urls_of(&games, |id| json!({ "cover": [url_of(id)] }));
    let cache = FakeImageCache::during(
        |_| true,
        |url, policy| {
            if let Some(failed) = policy.and_then(|p| p.on_network_error) {
                failed(&url, Some(403));
            }
            async {}.boxed()
        },
    );
    h.patch_settings(|s| s.scrapers.hltb.enabled = false);
    h.create(
        &[],
        Extras {
            image_cache: Some(cache.clone()),
            direct_sources: vec![FakeDirect::new(ArtSourceId::SteamCdn, urls, 1)],
            ..Default::default()
        },
    )
    .enqueue(&games, None);
    h.until_drained().await;
    let tried: HashSet<String> = cache.urls().into_iter().collect();
    assert!(games.iter().all(|id| tried.contains(&url_of(id))));
    assert!(no_cover_recorded_missing(&h));
}

#[tokio::test]
async fn lets_the_full_lane_start_beside_a_network_stage_that_runs_too_long() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    let held = Latch::new();
    let download = held.clone();
    let cache = FakeImageCache::during(|_| false, move |_, _| download.passed());
    let steam = text_steam().arc();
    h.no_hltb(&[]);
    h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache),
            full_lane_wait_max_ms: Some(30),
            ..Default::default()
        },
    )
    .enqueue(
        &ids(&[PORTAL, HADES]),
        seeds(vec![seed_url(
            HADES,
            ArtKind::Cover,
            "https://slow.cdn/hades.jpg",
        )]),
    );
    // Hades's download never answers; Portal 2 (no seed, no sources) is through the cover lane at once.
    h.until_within(2000, || steam.searches() == 1).await;
    assert_eq!(h.cover(HADES), None);
    held.open();
    h.until_drained().await;
    assert_eq!(
        h.cover(HADES).as_deref(),
        Some("media://cache/epic_hades/cover.jpg?v=1")
    );
}

/// Not in the TS tests: there the cover run holds on to its job, here it has to be handed on.
#[tokio::test]
async fn finishes_a_game_once_when_its_full_run_ends_before_its_cover_run() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let held = Latch::new();
    let download = held.clone();
    let downloads = AtomicUsize::new(0);
    // The cover lane's download hangs; the full lane's own, later one answers.
    let cache = FakeImageCache::during(
        |_| false,
        move |_, _| {
            if downloads.fetch_add(1, Ordering::SeqCst) == 0 {
                download.passed()
            } else {
                async {}.boxed()
            }
        },
    );
    let steam = text_steam().arc();
    h.no_hltb(&[]);
    h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache),
            full_lane_wait_max_ms: Some(30),
            ..Default::default()
        },
    )
    .enqueue(
        &ids(&[PORTAL]),
        seeds(vec![seed_url(
            PORTAL,
            ArtKind::Cover,
            "https://slow.cdn/portal.jpg",
        )]),
    );
    h.until_finished(1).await;
    held.open();
    sleep_ms(100).await;
    assert_eq!(h.finished().len(), 1);
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
    assert!(h.cover(PORTAL).is_some());
}

#[tokio::test]
async fn re_reads_the_local_caches_for_a_batch_that_starts_while_the_full_lane_is_still_busy() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[scanned(json!({})), steam_scan(440, "TF2")],
    );
    let steam = text_steam().delay(40).arc();
    let local_art = FakeLocalArt::new(Vec::new());
    h.no_hltb(&[]);
    let svc = h.create(
        &[&steam],
        Extras {
            local_art: Some(local_art.clone()),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL]), None);
    h.until(|| steam.searches() == 1).await;
    assert_eq!(local_art.resets(), 0);
    svc.enqueue(&ids(&["steam:440"]), None);
    assert_eq!(local_art.resets(), 1);
    h.until_drained().await;
    assert_eq!(local_art.resets(), 2);
}

#[tokio::test]
async fn never_lands_steams_drawn_stand_in_cover_png_under_the_jpeg_name_from_a_librarycache_seed()
{
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let seed = write_png(
        h.dir()
            .join("appcache")
            .join("librarycache")
            .join("620")
            .join("library_600x900.jpg"),
        600,
        900,
    )
    .await;
    let cache = FakeImageCache::new();
    h.create(&[], with_cache(&cache)).enqueue(
        &[],
        seeds_cover_only(vec![seed_path(PORTAL, ArtKind::Cover, &seed)]),
    );
    h.until_drained().await;
    assert!(cache.copies.lock().is_empty());
    assert_eq!(h.cover(PORTAL), None);
}

#[tokio::test]
async fn ignores_the_providers_librarycache_seeds_when_store_client_art_is_turned_off() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let seed = write_png(
        h.dir()
            .join("appcache")
            .join("librarycache")
            .join("620")
            .join("library_600x900.jpg"),
        300,
        450,
    )
    .await;
    let cache = FakeImageCache::new();
    h.patch_settings(|s| s.scrapers.local_art = false);
    h.create(&[], with_cache(&cache)).enqueue(
        &[],
        seeds_cover_only(vec![seed_path(PORTAL, ArtKind::Cover, &seed)]),
    );
    h.until_drained().await;
    assert!(cache.copies.lock().is_empty());
    assert_eq!(h.cover(PORTAL), None);
}

#[tokio::test]
async fn writes_each_full_lane_game_once_and_announces_the_batch_in_one_coalesced_library_changed()
{
    let h = Harness::new().await;
    let games = steam_library(&h, 5);
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "metadata": { "description": "d", "releaseDate": "2011-04-18" } }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .gives(json!({ "metadata": { "genres": ["Puzzle"] } }))
        .arc();
    let changed: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = Arc::clone(&changed);
    let _ = h.events.on(PlayOutEventName::LibraryChanged, move |event| {
        if let PlayOutEvent::LibraryChanged(p) = event {
            if p.reason == LibraryChangedReason::Metadata {
                seen.lock().push(p.game_ids.clone().unwrap_or_default());
            }
        }
    });
    h.patch_settings(|s| {
        s.scrapers.hltb.enabled = true;
        s.scrapers.art_priority = Vec::new();
    });
    h.create(
        &[&steam, &igdb],
        Extras {
            hltb: Some(hltb(|_, _, _| Some(json!({ "main": 5 })))),
            changed_interval_ms: Some(200),
            ..Default::default()
        },
    )
    .enqueue(&games, None);
    h.until_drained().await;
    for id in &games {
        assert_match(
            &h.game(id).metadata,
            json!({ "description": "d", "genres": ["Puzzle"], "hltb": { "main": 5 } }),
        );
    }
    // The status batch, then the first finished game at once and the rest of the window in one event: three
    // scrapers, HLTB and a status per game would have been 25 events before.
    let changed = changed.lock().clone();
    assert!(changed.len() <= 3, "{changed:?}");
    assert_eq!(changed[0].len(), 5);
    assert_eq!(
        sorted(changed[1..].iter().flatten().cloned()),
        sorted(games)
    );
}
