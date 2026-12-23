// Port of src/main/scrapers/metadata-service.missing-art.test.ts.
//
// "Refresh missing" fills missing art; cover-less runs are remembered (coverMissing) and retried after a back-off; a
// newly saved art key runs the same pass; a quit keeps the queue; TheGamesDB pauses after a 429. Fake library stores
// in a temp folder, fake scrapers / image cache, fake keys: no network.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use playout_shared::art_sources::{
    art_sources_configured, configured_art_sources, missing_art_kinds, MissingArtKind,
};
use playout_shared::defaults::default_settings;
use playout_shared::metadata_edit::MetadataEdit;
use playout_shared::types::{
    ArtKind, Game, GameMetadataStatus, MetadataCandidate, RemoteGameInfo, ScannedGame, ScraperId,
    ScrapersSettings, ScrapersSettingsRegion, Settings, SourceId,
};
use serde_json::{json, Value};
use tracing::Level;

use super::http::{HttpError, HttpErrorInfo, RateLimiter};
use super::image_cache::safe_game_id;
use super::metadata_service::{cover_missing_recently, failed_retry_delay_ms};
use super::metadata_service_tests::support::*;
use super::missing_art::{
    art_source_configured, check_art_sources_since_last_run, coverless_counts, missing_targets,
    queue_missing, read_saved_art_sources, save_art_sources, watch_art_keys, ArtKeyWatchDeps,
    ArtSourcesStartupDeps, CoverlessCounts, MissingArtLibrary, MissingArtMetadata,
    MissingArtSettings, QueueMissingOptions,
};
use super::test_helpers::{fake_game, json_response, stub_fetch, FetchRoute, FetchStub};
use super::thegamesdb::{
    create_the_games_db_scraper, TheGamesDbHttpOptions, TheGamesDbOptions, TGDB_RATE_LIMIT_PAUSE_MS,
};
use super::types::{ArtSourceId, EnqueueOptions, MetadataService, ScrapedResult, Scraper};
use crate::logger::{create_logger, Logger};

const PORTAL: &str = "steam:620";

fn rom() -> ScannedGame {
    rom_file("ps2/007 Nightfire (USA).chd", "007 - Nightfire")
}

fn rom_file(external_id: &str, title: &str) -> ScannedGame {
    serde_json::from_value(json!({
        "source": "rom",
        "externalId": external_id,
        "platformId": "ps2",
        "title": title,
        "launch": {
            "kind": "emulator",
            "systemId": "ps2",
            "romPath": "D:\\roms\\ps2\\007 Nightfire (USA).chd"
        },
        "tracking": { "mode": "spawned" }
    }))
    .expect("a valid ROM")
}

/// `createService(scrapers, extras)`: this file's image cache copies no local file and misses '/gone/' URLs.
fn create(h: &Harness, scrapers: &[&Arc<FakeScraper>], extras: Extras) -> MetadataService {
    h.create(
        scrapers,
        Extras {
            image_cache: Some(
                extras
                    .image_cache
                    .unwrap_or_else(FakeImageCache::remote_only),
            ),
            ..extras
        },
    )
}

fn resuming(delay_ms: u64) -> Extras {
    Extras {
        resume_delay_ms: Some(delay_ms),
        ..Default::default()
    }
}

fn force() -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        force: Some(true),
        ..Default::default()
    })
}

/// "Refresh missing" as the IPC handler runs it (refresh_metadata without ids or force).
fn refresh_missing(h: &Harness, svc: &MetadataService, log: &Logger) -> usize {
    queue_missing(
        &h.library,
        svc,
        log,
        "refresh missing",
        QueueMissingOptions::default(),
    )
}

/// A SteamGridDB that supplies this media only.
fn sgdb_giving(media: Value) -> Arc<FakeScraper> {
    FakeScraper::new(ScraperId::Steamgriddb)
        .gives(json!({ "media": media }))
        .arc()
}

fn steam_text() -> Arc<FakeScraper> {
    FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "metadata": { "description": "new text" } }))
        .arc()
}

fn cover_missing_count(h: &Harness, id: &str) -> Option<i64> {
    h.game(id).metadata.cover_missing.map(|m| m.count)
}

// describe('Refresh missing fills missing art')

#[tokio::test]
async fn finds_the_cover_of_a_matched_rom_once_a_steamgriddb_key_is_saved_text_and_edits_stay() {
    let h = Harness::new().await;
    let key = Arc::new(AtomicBool::new(false));
    let saved = Arc::clone(&key);
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .configured(move || saved.load(Ordering::SeqCst))
        .gives(json!({
            "metadata": { "sources": { "steamgriddb": "77" }, "description": "not wanted" },
            "media": { "cover": "https://sgdb/cover.png", "hero": "https://sgdb/hero.png" }
        }))
        .arc();
    h.patch_settings(|s| s.scrapers.art_priority = vec![ScraperId::Steamgriddb]);
    h.scan(SourceId::Rom, &[rom()]);
    let id = h.library.games()[0].id.clone();
    let svc = create(
        &h,
        &[&sgdb],
        Extras {
            hltb: Some(hltb(|_, _, _| Some(json!({ "main": 10 })))),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[&id]), None);
    h.until_drained().await;
    let game = h.game(&id);
    // HLTB alone is a find: 'done', but without a cover, which is remembered.
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(game.media.cover, None);
    assert_eq!(cover_missing_count(&h, &id), Some(1));
    assert_eq!(sgdb.searches(), 0);
    let edit = MetadataEdit {
        description: Some("My own words".to_string()),
        ..Default::default()
    };
    h.library
        .set_metadata_edit(&id, edit, None)
        .expect("edited");
    h.apply(
        &id,
        json!({ "metadata": { "description": "scraped text" } }),
    );

    // The user saves a (fake) key and presses Refresh missing.
    key.store(true, Ordering::SeqCst);
    h.patch_settings(|s| s.scrapers.steamgriddb.api_key = "fake-key".to_string());
    h.clear_progress();
    assert_eq!(refresh_missing(&h, &svc, &Logger::silent()), 1);
    h.until_drained().await;
    let game = h.game(&id);
    assert_eq!(sgdb.searches(), 1);
    let folder = safe_game_id(&id);
    assert_same(
        &game.media,
        json!({
            "cover": format!("media://cache/{folder}/cover.jpg?v=1"),
            "hero": format!("media://cache/{folder}/hero.jpg?v=1")
        }),
    );
    assert_match(
        &game.metadata.sources,
        json!({ "art:cover": "steamgriddb", "steamgriddb": "77" }),
    );
    // Text, HLTB and the user's edit are as they were; the status stays 'done'.
    assert_match(
        &game.metadata,
        json!({ "description": "scraped text", "hltb": { "main": 10 } }),
    );
    assert_match(
        &game.user.metadata_edits,
        json!({ "description": "My own words" }),
    );
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(game.metadata.cover_missing, None);
    // No screenshots were asked for: only the missing cover, hero, logo and icon.
    let calls = sgdb.calls.lock();
    assert!(calls
        .kinds
        .iter()
        .flatten()
        .all(|kinds| !kinds.contains(&ArtKind::Screenshot)));
}

/// A game for the target rules: 'done' with this metadata and media unless told otherwise.
fn plain_game(id: &str, metadata: Value, media: Value) -> Game {
    let mut game = fake_game(SourceId::Steam, id, None);
    game.id = id.to_string();
    game.metadata_status = GameMetadataStatus::Done;
    game.metadata = serde_json::from_value(metadata).expect("valid metadata");
    game.media = serde_json::from_value(media).expect("valid media");
    game
}

#[test]
fn skips_games_with_all_their_art_with_custom_art_and_remote_games() {
    let every = json!({ "cover": "c", "hero": "h", "logo": "l", "icon": "i" });
    let all = plain_game("a", json!({}), every);
    let mut custom = plain_game(
        "b",
        json!({}),
        json!({ "hero": "h", "logo": "l", "icon": "i" }),
    );
    custom.user = serde_json::from_value(json!({ "customMedia": { "cover": "C:\\mine.png" } }))
        .expect("valid user data");
    let mut remote = plain_game("c", json!({}), json!({}));
    remote.remote = Some(RemoteGameInfo {
        host_id: "h".to_string(),
        host_name: "Host".to_string(),
        ..Default::default()
    });
    let no_logo = plain_game(
        "d",
        json!({}),
        json!({ "cover": "c", "hero": "h", "icon": "i" }),
    );
    let pending = Game {
        id: "e".to_string(),
        metadata_status: GameMetadataStatus::Pending,
        ..all.clone()
    };
    let games = [all, custom, remote.clone(), no_logo.clone(), pending];
    assert_eq!(missing_targets(&games, None), ["d", "e"]);
    assert_eq!(missing_art_kinds(&no_logo), [MissingArtKind::Logo]);
    assert_eq!(missing_art_kinds(&remote), []);
}

struct Games(Vec<Game>);

impl MissingArtLibrary for Games {
    fn games(&self) -> Vec<Game> {
        self.0.clone()
    }
}

#[derive(Default)]
struct EnqueueSpy(Mutex<Vec<(Vec<String>, EnqueueOptions)>>);

impl MissingArtMetadata for EnqueueSpy {
    fn enqueue(&self, game_ids: &[String], options: EnqueueOptions) -> usize {
        self.0.lock().push((game_ids.to_vec(), options));
        game_ids.len()
    }
}

#[test]
fn the_start_up_pass_skips_games_whose_cover_look_already_ran_since_the_process_start() {
    let start = parse_ms("2026-11-26T10:00:00Z");
    let tried = |id: &str, at: &str| {
        plain_game(
            id,
            json!({ "coverMissing": { "at": at, "count": 1 } }),
            json!({}),
        )
    };
    let legacy = plain_game("a", json!({}), json!({}));
    let before = tried("b", "2026-11-26T09:00:00Z");
    let just_tried = tried("c", "2026-11-26T10:00:11Z");
    let pending = Game {
        id: "d".to_string(),
        metadata_status: GameMetadataStatus::Pending,
        ..just_tried.clone()
    };
    let games = vec![legacy, before, just_tried, pending];
    assert_eq!(missing_targets(&games, None), ["a", "b", "c", "d"]);
    assert_eq!(missing_targets(&games, Some(start)), ["a", "b", "d"]);
    let enqueue = EnqueueSpy::default();
    queue_missing(
        &Games(games),
        &enqueue,
        &Logger::silent(),
        "art source set up since last run",
        QueueMissingOptions {
            skip_tried_since: Some(start),
        },
    );
    let calls = enqueue.0.lock();
    assert_eq!(calls.len(), 1);
    let (queued, options) = &calls[0];
    assert_eq!(*queued, ["a", "b", "d"]);
    assert_eq!(options.retry_failed, Some(true));
    assert_eq!(options.missing_art, Some(true));
    assert_eq!((options.force, options.cover_only), (None, None));
    assert_eq!(options.offline, None);
    assert!(options.seeds.is_none());
}

#[tokio::test]
async fn returns_0_and_logs_a_line_when_nothing_is_missing() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "media": { "cover": "c", "hero": "h", "logo": "l", "icon": "i" }
        }),
    );
    let svc = create(&h, &[], Extras::default());
    let log = create_logger("test");
    let capture = LogCapture::start();
    assert_eq!(refresh_missing(&h, &svc, &log), 0);
    let expected =
        "refresh missing: 0 of 0 game(s) without finished metadata or with missing art queued";
    let lines = capture.lines(Level::INFO);
    assert!(lines.iter().any(|line| line == expected), "{lines:?}");
}

#[tokio::test]
async fn does_not_ask_again_for_a_url_recorded_as_missing_refresh_all_does() {
    let h = Harness::new().await;
    const GONE: &str = "https://cdn/gone/620.jpg";
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "metadata": { "sources": { "art:cover:missing": GONE } }
        }),
    );
    let cache = FakeImageCache::remote_only();
    let cdn = FakeDirect::new(
        ArtSourceId::SteamCdn,
        json!({ (PORTAL): { "cover": [GONE] } }),
        1,
    );
    h.no_hltb(&[]);
    let svc = create(
        &h,
        &[],
        Extras {
            direct_sources: vec![cdn.clone()],
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    );
    assert_eq!(refresh_missing(&h, &svc, &Logger::silent()), 1);
    h.until_drained().await;
    assert!(!cdn.batches.lock().is_empty());
    assert!(!cache.urls().iter().any(|url| url == GONE));
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);

    h.clear_progress();
    svc.enqueue(&ids(&[PORTAL]), force());
    h.until_drained().await;
    assert!(cache.urls().iter().any(|url| url == GONE));
}

#[tokio::test]
async fn fills_only_the_kinds_a_game_lacks_a_small_cover_it_has_is_not_replaced() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "media": {
                "cover": "media://old-cover.jpg",
                "hero": "media://h.jpg",
                "icon": "media://i.jpg"
            },
            "metadata": { "sources": { "art:cover": "steam", "art:cover:quality": "small" } }
        }),
    );
    let sgdb = sgdb_giving(json!({ "cover": "https://sgdb/c.png", "logo": "https://sgdb/l.png" }));
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    let svc = create(&h, &[&sgdb], Extras::default());
    assert_eq!(refresh_missing(&h, &svc, &Logger::silent()), 1);
    h.until_drained().await;
    let media = h.game(PORTAL).media;
    assert_eq!(
        media.logo.as_deref(),
        Some("media://cache/steam_620/logo.jpg?v=1")
    );
    assert_eq!(media.cover.as_deref(), Some("media://old-cover.jpg"));
    assert_eq!(h.source(PORTAL, "art:cover").as_deref(), Some("steam"));
}

#[tokio::test]
async fn ignores_the_back_offs_without_erasing_them_a_landed_cover_clears_them() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    let at = iso_ago(0);
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "metadata": {
                "coverMissing": { "at": at, "count": 2 },
                "scrapeMissed": { "at": at, "count": 1 }
            }
        }),
    );
    let sgdb = sgdb_giving(json!({ "cover": "https://sgdb/c.png" }));
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    let svc = create(&h, &[&sgdb], Extras::default());
    // An automatic enqueue waits the back-off out.
    assert_eq!(svc.enqueue(&ids(&[PORTAL]), None), 0);
    assert_eq!(refresh_missing(&h, &svc, &Logger::silent()), 1);
    h.until_drained().await;
    let game = h.game(PORTAL);
    assert!(game.media.cover.is_some());
    assert_eq!(game.metadata.cover_missing, None);
    assert_eq!(game.metadata.scrape_missed, None);
}

// describe('coverMissing')

#[tokio::test]
async fn is_recorded_for_a_cover_less_run_counted_up_and_cleared_by_a_cover() {
    let h = Harness::new().await;
    let art = Arc::new(AtomicBool::new(false));
    let has_art = Arc::clone(&art);
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .result(move |_, _| {
            let media = if has_art.load(Ordering::SeqCst) {
                json!({ "cover": "https://igdb/c.jpg" })
            } else {
                json!({})
            };
            scraped(json!({ "metadata": { "description": "text" }, "media": media }))
        })
        .arc();
    h.no_hltb(&[ScraperId::Igdb]);
    h.scan(SourceId::Rom, &[rom()]);
    let id = h.library.games()[0].id.clone();
    let svc = create(&h, &[&igdb], Extras::default());
    svc.enqueue(&ids(&[&id]), None);
    h.until_drained().await;
    assert_eq!(h.status(&id), GameMetadataStatus::Done);
    assert_eq!(cover_missing_count(&h, &id), Some(1));
    h.clear_progress();
    svc.enqueue(&ids(&[&id]), force());
    h.until_drained().await;
    assert_eq!(cover_missing_count(&h, &id), Some(2));
    art.store(true, Ordering::SeqCst);
    h.clear_progress();
    svc.enqueue(&ids(&[&id]), force());
    h.until_drained().await;
    assert!(h.cover(&id).is_some());
    assert_eq!(cover_missing_count(&h, &id), None);
}

#[tokio::test]
async fn backs_automatic_retries_off_1_h_doubling_art_only_no_text_re_scrape() {
    const MINUTE: i64 = 60 * 1000;
    let now = parse_ms("2026-11-26T12:00:00Z");
    let recent = |count: i64, age_ms: i64| {
        let game = plain_game(
            "a",
            json!({ "coverMissing": { "at": iso(now - age_ms), "count": count } }),
            json!({}),
        );
        cover_missing_recently(&game, Some(now))
    };
    assert_eq!(failed_retry_delay_ms(1), 60 * MINUTE);
    assert!(recent(1, 30 * MINUTE));
    assert!(!recent(1, 61 * MINUTE));
    assert!(recent(2, 61 * MINUTE));
    assert!(!cover_missing_recently(
        &plain_game("a", json!({}), json!({})),
        Some(now)
    ));

    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    let steam = steam_text();
    let sgdb = sgdb_giving(json!({ "cover": "https://sgdb/c.png" }));
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    h.apply(
        PORTAL,
        json!({
            "status": "done",
            "metadata": {
                "description": "old text",
                "coverMissing": { "at": iso_ago(120 * MINUTE), "count": 1 }
            }
        }),
    );
    // The start-up resume pass picks up the cover-less game whose back-off ran out.
    create(&h, &[&steam, &sgdb], resuming(10));
    h.until(|| h.cover(PORTAL).is_some()).await;
    h.until_drained().await;
    assert_eq!(steam.searches(), 0);
    assert_eq!(
        h.game(PORTAL).metadata.description.as_deref(),
        Some("old text")
    );
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
}

// describe('games scraped before 0.9.82 (no coverMissing marker)')

/// A 'done' game without a cover and without the marker, as an older version left it; its scrapers (steam, sgdb).
fn legacy_coverless(h: &Harness) -> (Arc<FakeScraper>, Arc<FakeScraper>) {
    h.scan(SourceId::Steam, &[steam_scan(620, "Portal 2")]);
    h.apply(
        PORTAL,
        json!({ "status": "done", "metadata": { "description": "old text" } }),
    );
    assert_eq!(cover_missing_count(h, PORTAL), None);
    h.sgdb_on(&[ScraperId::Steamgriddb]);
    (steam_text(), sgdb_giving(json!({})))
}

#[tokio::test]
async fn are_picked_by_the_start_up_retry_art_only_the_run_records_the_marker() {
    let h = Harness::new().await;
    let (steam, sgdb) = legacy_coverless(&h);
    assert_eq!(
        coverless_counts(&h.library.games(), None),
        CoverlessCounts { due: 1, waiting: 0 }
    );
    let svc = create(&h, &[&steam, &sgdb], resuming(10));
    h.until(|| sgdb.fetches() > 0).await;
    h.until(|| cover_missing_count(&h, PORTAL).is_some()).await;
    h.until_drained().await;
    assert_eq!(steam.searches(), 0);
    let game = h.game(PORTAL);
    assert_eq!(game.metadata.description.as_deref(), Some("old text"));
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(cover_missing_count(&h, PORTAL), Some(1));
    assert_eq!(
        coverless_counts(&h.library.games(), None),
        CoverlessCounts { due: 0, waiting: 1 }
    );
    // Within the back-off an automatic enqueue leaves it alone.
    assert_eq!(svc.enqueue(&ids(&[PORTAL]), None), 0);
}

#[tokio::test]
async fn are_picked_by_an_automatic_enqueue_as_art_only_then_wait_out_the_back_off() {
    let h = Harness::new().await;
    let (steam, sgdb) = legacy_coverless(&h);
    let svc = create(&h, &[&steam, &sgdb], Extras::default());
    assert_eq!(svc.enqueue(&ids(&[PORTAL]), None), 1);
    h.until_drained().await;
    assert_eq!(steam.searches(), 0);
    assert_eq!(sgdb.fetches(), 1);
    assert_eq!(
        h.game(PORTAL).metadata.description.as_deref(),
        Some("old text")
    );
    assert_eq!(cover_missing_count(&h, PORTAL), Some(1));
    assert_eq!(svc.enqueue(&ids(&[PORTAL]), None), 0);
    assert_eq!(sgdb.fetches(), 1);
}

#[tokio::test]
async fn do_not_ask_the_art_chain_when_a_store_seed_brings_the_cover() {
    let h = Harness::new().await;
    let (steam, sgdb) = legacy_coverless(&h);
    let svc = create(&h, &[&steam, &sgdb], Extras::default());
    svc.enqueue(
        &[],
        Some(EnqueueOptions {
            seeds: Some(vec![seed_url(
                PORTAL,
                ArtKind::Cover,
                "https://cdn/620.jpg",
            )]),
            ..Default::default()
        }),
    );
    h.until_drained().await;
    assert!(h.cover(PORTAL).is_some());
    assert_eq!(sgdb.fetches(), 0);
    assert_eq!(steam.searches(), 0);
    assert_eq!(cover_missing_count(&h, PORTAL), None);
}

#[tokio::test]
async fn are_not_picked_at_start_up_when_auto_scrape_is_off() {
    let h = Harness::new().await;
    let (steam, sgdb) = legacy_coverless(&h);
    h.patch_settings(|s| s.scrapers.auto_scrape = false);
    create(&h, &[&steam, &sgdb], resuming(10));
    sleep_ms(100).await;
    assert_eq!(sgdb.fetches(), 0);
    assert_eq!(cover_missing_count(&h, PORTAL), None);
}

// describe('quit keeps the queue')

#[tokio::test]
async fn leaves_unfinished_games_pending_for_the_resume_pass_finished_before_ones_done() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[steam_scan(620, "Portal 2"), steam_scan(440, "TF2")],
    );
    h.apply("steam:440", json!({ "status": "done" }));
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "metadata": { "description": "d" } }))
        .arc();
    h.no_hltb(&[]);
    let svc = create(
        &h,
        &[&steam],
        Extras {
            local_art: Some(FakeLocalArt::slow(40)),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL]), None);
    svc.enqueue(&ids(&["steam:440"]), force());
    svc.dispose();
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Pending);
    assert_eq!(h.status("steam:440"), GameMetadataStatus::Done);

    // The next start resumes the pending game.
    create(&h, &[&steam], resuming(10));
    h.until(|| h.status(PORTAL) == GameMetadataStatus::Done)
        .await;
    assert_eq!(h.game(PORTAL).metadata.description.as_deref(), Some("d"));
}

// describe('TheGamesDB HTTP 429')

/// Every request answered with a 429.
fn rate_limited() -> FetchStub {
    stub_fetch(vec![(
        "https://",
        FetchRoute::new(|_| json_response(&json!({ "code": 429 }), 429)),
    )])
}

fn tgdb_settings() -> Settings {
    let mut settings = default_settings();
    settings.scrapers.thegamesdb.api_key = "fake-key".to_string();
    settings
}

fn snes_game() -> Game {
    let mut game = fake_game(SourceId::Rom, "snes:1", None);
    game.title = "X".to_string();
    game.platform_id = "snes".to_string();
    game
}

fn is_http_error(result: &anyhow::Result<Vec<MetadataCandidate>>) -> bool {
    result
        .as_ref()
        .is_err_and(|err| err.downcast_ref::<HttpError>().is_some())
}

#[tokio::test]
async fn pauses_the_source_for_an_hour_and_logs_it_once() {
    let clock = Arc::new(AtomicI64::new(1_000_000));
    let now = Arc::clone(&clock);
    let fetch = rate_limited();
    let log = create_logger("test");
    let capture = LogCapture::start();
    let tgdb = create_the_games_db_scraper(TheGamesDbOptions {
        now: Some(Arc::new(move || now.load(Ordering::SeqCst))),
        http: Some(TheGamesDbHttpOptions {
            retries: Some(0),
            ..Default::default()
        }),
        log: Some(log),
        ..Default::default()
    });
    let settings = tgdb_settings();
    let game = snes_game();
    assert!(is_http_error(&tgdb.search(&game, &settings, None).await));
    assert!(!tgdb.available());
    assert!(is_http_error(&tgdb.search(&game, &settings, None).await));
    assert_eq!(fetch.calls().len(), 1);
    let warnings = capture.lines(Level::WARN);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    // Still configured: a pause is not a removed key.
    assert!(tgdb.is_configured(&settings));
    clock.fetch_add(TGDB_RATE_LIMIT_PAUSE_MS, Ordering::SeqCst);
    assert!(tgdb.available());
}

#[tokio::test]
async fn does_not_count_a_paused_source_as_a_per_game_error() {
    let h = Harness::new().await;
    let paused = Arc::new(AtomicBool::new(false));
    let (is_paused, pause) = (Arc::clone(&paused), Arc::clone(&paused));
    let tgdb = FakeScraper::new(ScraperId::Thegamesdb)
        .available(move || !is_paused.load(Ordering::SeqCst))
        .search_error_with(move || {
            pause.store(true, Ordering::SeqCst);
            let info = HttpErrorInfo {
                status: 429,
                url: "https://x".to_string(),
                body: None,
                status_text: None,
                retry_after_ms: None,
            };
            Some(HttpError::new("TheGamesDB: rate limit", info).into())
        })
        .arc();
    h.no_hltb(&[]);
    h.scan(SourceId::Rom, &[rom(), rom_file("ps2/b.chd", "B")]);
    let games: Vec<String> = h.library.games().into_iter().map(|g| g.id).collect();
    create(&h, &[&tgdb], Extras::default()).enqueue(&games, None);
    h.until_drained().await;
    // The first game's request hit the 429; the source then left the chain: one request in all.
    assert_eq!(tgdb.searches(), 1);
    assert_eq!(games.len(), 2);
    for id in &games {
        // Neither an error nor a real miss: the source was not asked (or refused to answer).
        let missed = h.game(id).metadata.scrape_missed;
        assert_eq!(missed.as_ref().and_then(|m| m.errors), None);
        assert_eq!(missed.map_or(0, |m| m.count), 0);
        assert_eq!(cover_missing_count(&h, id).unwrap_or(0), 0);
    }
}

#[tokio::test]
async fn sends_a_429_once_no_retries_and_drops_requests_that_waited_in_the_rate_limiter() {
    let fetch = rate_limited();
    // The production retry count (3) with no waits; a limiter that holds the second request ~100 ms.
    let tgdb = create_the_games_db_scraper(TheGamesDbOptions {
        http: Some(TheGamesDbHttpOptions {
            delays_ms: Some(vec![0]),
            ..Default::default()
        }),
        limiter: Some(Arc::new(RateLimiter::new(10.0, 1.0))),
        log: Some(Logger::silent()),
        ..Default::default()
    });
    let settings = tgdb_settings();
    let game = snes_game();
    let (first, second) = tokio::join!(
        tgdb.search(&game, &settings, None),
        tgdb.search(&game, &settings, None)
    );
    assert!(first.is_err());
    assert!(second.is_err());
    assert_eq!(fetch.calls().len(), 1);
}

// describe('a newly saved art key')

type SettingsListener = Arc<dyn Fn(&Settings) + Send + Sync>;

/// Settings a test changes by hand.
struct SettingsSource {
    current: Mutex<Settings>,
    listeners: Mutex<Vec<SettingsListener>>,
}

impl SettingsSource {
    fn new(initial: Settings) -> Arc<Self> {
        Arc::new(SettingsSource {
            current: Mutex::new(initial),
            listeners: Mutex::default(),
        })
    }

    fn set(&self, patch: impl FnOnce(&mut ScrapersSettings)) {
        self.set_all(|settings| patch(&mut settings.scrapers));
    }

    fn set_all(&self, patch: impl FnOnce(&mut Settings)) {
        let next = {
            let mut current = self.current.lock();
            patch(&mut current);
            current.clone()
        };
        let listeners = self.listeners.lock().clone();
        for listener in listeners {
            listener(&next);
        }
    }

    fn set_sgdb_key(&self, key: &str) {
        self.set(|s| s.steamgriddb.api_key = key.to_string());
    }
}

impl MissingArtSettings for SettingsSource {
    fn get(&self) -> Settings {
        self.current.lock().clone()
    }

    fn on_change(&self, listener: SettingsListener) {
        self.listeners.lock().push(listener);
    }
}

/// A scraper of which only its id and `isConfigured` are asked.
struct KeySource {
    id: ScraperId,
    configured: fn(&ScrapersSettings) -> bool,
}

#[async_trait]
impl Scraper for KeySource {
    fn id(&self) -> ScraperId {
        self.id
    }

    fn is_configured(&self, settings: &Settings) -> bool {
        (self.configured)(&settings.scrapers)
    }

    async fn search(
        &self,
        _game: &Game,
        _settings: &Settings,
        _query: Option<&str>,
    ) -> anyhow::Result<Vec<MetadataCandidate>> {
        anyhow::bail!("not asked in these tests")
    }

    async fn fetch(
        &self,
        _game: &Game,
        _candidate: &MetadataCandidate,
        _settings: &Settings,
        _kinds: Option<&[ArtKind]>,
    ) -> anyhow::Result<ScrapedResult> {
        anyhow::bail!("not asked in these tests")
    }
}

fn sgdb_key() -> Arc<dyn Scraper> {
    Arc::new(KeySource {
        id: ScraperId::Steamgriddb,
        configured: |s| !s.steamgriddb.api_key.trim().is_empty(),
    })
}

fn screenscraper_key() -> Arc<dyn Scraper> {
    Arc::new(KeySource {
        id: ScraperId::Screenscraper,
        configured: |s| {
            !s.screenscraper.dev_id.trim().is_empty()
                && !s.screenscraper.dev_password.trim().is_empty()
        },
    })
}

fn igdb_key() -> Arc<dyn Scraper> {
    Arc::new(KeySource {
        id: ScraperId::Igdb,
        configured: |s| {
            !s.igdb.client_id.trim().is_empty() && !s.igdb.client_secret.trim().is_empty()
        },
    })
}

/// `vi.fn()` as the missing-art pass.
#[derive(Clone, Default)]
struct RunSpy(Arc<AtomicUsize>);

impl RunSpy {
    fn hook(&self) -> Arc<dyn Fn() + Send + Sync> {
        let calls = Arc::clone(&self.0);
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
        })
    }

    fn calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

/// `vi.advanceTimersByTime(ms)`: the timers that came due have run when it returns.
async fn advance(ms: u64) {
    // The watch's timer task starts its wait first.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

fn watch_deps(
    settings: &Arc<SettingsSource>,
    scrapers: Vec<Arc<dyn Scraper>>,
    run: &RunSpy,
    delay_ms: Option<u64>,
) -> ArtKeyWatchDeps {
    ArtKeyWatchDeps {
        settings: Arc::clone(settings) as Arc<dyn MissingArtSettings>,
        scrapers,
        run: run.hook(),
        log: Logger::silent(),
        delay_ms,
        save: None,
    }
}

#[tokio::test(start_paused = true)]
async fn runs_the_missing_art_pass_once_debounced_not_for_other_changes_nor_at_start_up() {
    let src = SettingsSource::new(default_settings());
    let run = RunSpy::default();
    let watch = watch_art_keys(watch_deps(&src, vec![sgdb_key()], &run, Some(3000)));
    advance(10_000).await;
    assert_eq!(run.calls(), 0);
    src.set_all(|s| s.ui.animations = !s.ui.animations);
    advance(10_000).await;
    assert_eq!(run.calls(), 0);
    // Typing the key: every keystroke saves.
    for key in ["a", "ab", "abc"] {
        src.set_sgdb_key(key);
        advance(1000).await;
    }
    assert_eq!(run.calls(), 0);
    advance(3000).await;
    assert_eq!(run.calls(), 1);
    // Already set up: further edits do not run it again.
    src.set_sgdb_key("abcd");
    advance(10_000).await;
    assert_eq!(run.calls(), 1);
    // Cleared before the delay is over: nothing runs.
    src.set_sgdb_key("");
    src.set_sgdb_key("new");
    src.set_sgdb_key("");
    advance(10_000).await;
    assert_eq!(run.calls(), 1);
    watch.dispose();
}

#[tokio::test(start_paused = true)]
async fn runs_again_when_another_source_is_set_up_beside_one_that_already_was() {
    let mut initial = default_settings();
    initial.scrapers.steamgriddb.api_key = "fake".to_string();
    let src = SettingsSource::new(initial);
    let run = RunSpy::default();
    let _watch = watch_art_keys(watch_deps(
        &src,
        vec![sgdb_key(), screenscraper_key()],
        &run,
        Some(3000),
    ));
    src.set(|s| s.screenscraper.dev_id = "dev".to_string());
    advance(10_000).await;
    assert_eq!(run.calls(), 0);
    src.set(|s| s.screenscraper.dev_password = "pw".to_string());
    advance(1000).await;
    assert_eq!(run.calls(), 0);
    advance(3000).await;
    assert_eq!(run.calls(), 1);
    src.set(|s| s.screenscraper.dev_password = "pw2".to_string());
    advance(10_000).await;
    assert_eq!(run.calls(), 1);
}

#[tokio::test(start_paused = true)]
async fn does_not_run_when_a_key_was_already_there_at_start_up() {
    let mut initial = default_settings();
    initial.scrapers.steamgriddb.api_key = "fake".to_string();
    let src = SettingsSource::new(initial);
    let run = RunSpy::default();
    let _watch = watch_art_keys(watch_deps(&src, vec![sgdb_key()], &run, None));
    src.set(|s| s.region = ScrapersSettingsRegion::Eu);
    advance(10_000).await;
    assert_eq!(run.calls(), 0);
}

#[tokio::test(start_paused = true)]
async fn tells_the_save_hook_the_set_up_sources_a_pending_one_only_after_its_pass() {
    let src = SettingsSource::new(default_settings());
    let run = RunSpy::default();
    let saved: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let calls = Arc::clone(&saved);
    let _watch = watch_art_keys(ArtKeyWatchDeps {
        save: Some(Arc::new(move |ids| calls.lock().push(ids))),
        ..watch_deps(&src, vec![sgdb_key()], &run, Some(3000))
    });
    let last = || saved.lock().last().cloned();
    src.set_sgdb_key("k");
    // Waiting for its pass: not remembered yet (a quit now runs it at the next start).
    assert_eq!(last(), Some(Vec::new()));
    advance(3000).await;
    assert_eq!(run.calls(), 1);
    assert_eq!(last(), Some(ids(&["steamgriddb"])));
    let calls = saved.lock().len();
    src.set_all(|s| s.ui.animations = !s.ui.animations);
    assert_eq!(saved.lock().len(), calls);
    src.set_sgdb_key("");
    assert_eq!(last(), Some(Vec::new()));
}

#[test]
fn the_shared_rule_agrees_with_the_scrapers() {
    let mut s = default_settings();
    let configured = |s: &Settings| -> Vec<&'static str> {
        configured_art_sources(&s.scrapers)
            .iter()
            .map(|id| id.as_str())
            .collect()
    };
    assert!(!art_sources_configured(&s));
    assert!(!art_source_configured(&[sgdb_key()], &s));
    s.scrapers.screenscraper.dev_id = "dev".to_string();
    assert!(!art_sources_configured(&s));
    s.scrapers.screenscraper.dev_password = "pw".to_string();
    assert_eq!(configured(&s), ["screenscraper"]);
    s.scrapers.igdb.client_id = "id".to_string();
    s.scrapers.igdb.client_secret = "secret".to_string();
    s.scrapers.thegamesdb.api_key = "k".to_string();
    s.scrapers.steamgriddb.api_key = " ".to_string();
    assert_eq!(configured(&s), ["screenscraper", "igdb", "thegamesdb"]);
}

// describe('art sources remembered across runs')

fn art_file(h: &Harness) -> PathBuf {
    h.dir().join("missing-art.json")
}

async fn check(h: &Harness, settings: &Settings, run: &RunSpy, log: Logger) -> bool {
    check_art_sources_since_last_run(ArtSourcesStartupDeps {
        file: art_file(h),
        settings: SettingsSource::new(settings.clone()),
        scrapers: vec![sgdb_key(), igdb_key()],
        library: Arc::clone(&h.library) as Arc<dyn MissingArtLibrary>,
        run: run.hook(),
        log,
    })
    .await
    .expect("checked")
}

#[tokio::test]
async fn runs_once_for_a_source_set_up_since_the_last_run_not_when_nothing_changed() {
    let h = Harness::new().await;
    let quiet = Logger::silent;
    let mut s = default_settings();
    s.scrapers.steamgriddb.api_key = "fake-secret-key".to_string();
    let run = RunSpy::default();
    // No file yet (first start of this version) and a source set up: the pass runs.
    assert!(check(&h, &s, &run, quiet()).await);
    assert_eq!(run.calls(), 1);
    let raw = tokio::fs::read_to_string(art_file(&h)).await.expect("read");
    let parsed: Value = serde_json::from_str(&raw).expect("JSON");
    assert_eq!(parsed, json!({ "sources": ["steamgriddb"] }));
    // Ids only, never a key.
    assert!(!raw.contains("fake-secret-key"));
    // The next starts: unchanged, nothing runs.
    assert!(!check(&h, &s, &run, quiet()).await);
    assert!(!check(&h, &s, &run, quiet()).await);
    assert_eq!(run.calls(), 1);
    // IGDB signed in while PlayOut was closed: one more pass.
    s.scrapers.igdb.client_id = "id".to_string();
    s.scrapers.igdb.client_secret = "secret".to_string();
    assert!(check(&h, &s, &run, quiet()).await);
    assert_eq!(run.calls(), 2);
    assert_eq!(
        read_saved_art_sources(&art_file(&h)).await,
        Some(ids(&["igdb", "steamgriddb"]))
    );
    // A source removed: remembered as gone, nothing runs.
    s.scrapers.steamgriddb.api_key = String::new();
    assert!(!check(&h, &s, &run, quiet()).await);
    assert_eq!(
        read_saved_art_sources(&art_file(&h)).await,
        Some(ids(&["igdb"]))
    );
    assert_eq!(run.calls(), 2);
}

#[tokio::test]
async fn without_any_source_nothing_runs_the_empty_list_is_written() {
    let h = Harness::new().await;
    let run = RunSpy::default();
    assert!(!check(&h, &default_settings(), &run, Logger::silent()).await);
    assert_eq!(run.calls(), 0);
    assert_eq!(
        read_saved_art_sources(&art_file(&h)).await,
        Some(Vec::new())
    );
}

#[tokio::test]
async fn treats_a_missing_or_corrupt_file_as_empty_and_rewrites_it() {
    let h = Harness::new().await;
    let file = art_file(&h);
    assert_eq!(read_saved_art_sources(&file).await, None);
    write_file(&file, b"{not json").await;
    assert_eq!(read_saved_art_sources(&file).await, None);
    let mut s = default_settings();
    s.scrapers.steamgriddb.api_key = "fake".to_string();
    let run = RunSpy::default();
    assert!(check(&h, &s, &run, Logger::silent()).await);
    assert_eq!(run.calls(), 1);
    assert_eq!(
        read_saved_art_sources(&file).await,
        Some(ids(&["steamgriddb"]))
    );
    write_file(&file, br#"{"sources":"x"}"#).await;
    assert_eq!(read_saved_art_sources(&file).await, None);
}

#[tokio::test]
async fn writes_the_list_atomically_through_one_fixed_temporary_sibling_which_never_stays_behind() {
    let h = Harness::new().await;
    let file = art_file(&h);
    save_art_sources(&file, &ids(&["steamgriddb"]))
        .await
        .expect("saved");
    save_art_sources(&file, &ids(&["igdb", "steamgriddb"]))
        .await
        .expect("saved");
    assert_eq!(
        read_saved_art_sources(&file).await,
        Some(ids(&["igdb", "steamgriddb"]))
    );
    let left: Vec<String> = std::fs::read_dir(h.dir())
        .expect("listed")
        .map(|entry| {
            let name = entry.expect("an entry").file_name();
            name.to_string_lossy().into_owned()
        })
        .filter(|name| name.starts_with("missing-art"))
        .collect();
    assert_eq!(left, ["missing-art.json"]);
}

#[tokio::test]
async fn logs_the_set_up_sources_and_the_cover_less_games_due_vs_waiting() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[steam_scan(620, "Portal 2"), steam_scan(440, "TF2")],
    );
    h.apply(PORTAL, json!({ "status": "done" }));
    h.apply(
        "steam:440",
        json!({
            "status": "done",
            "metadata": { "coverMissing": { "at": iso_ago(0), "count": 1 } }
        }),
    );
    let mut s = default_settings();
    s.scrapers.steamgriddb.api_key = "fake".to_string();
    let log = create_logger("test");
    let capture = LogCapture::start();
    check(&h, &s, &RunSpy::default(), log).await;
    let expected =
        "art sources set up: steamgriddb; games without a cover: 1 due, 1 waiting on their back-off";
    let lines = capture.lines(Level::INFO);
    assert!(lines.iter().any(|line| line == expected), "{lines:?}");
}
