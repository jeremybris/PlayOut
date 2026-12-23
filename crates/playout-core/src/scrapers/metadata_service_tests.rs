// Port of src/main/scrapers/metadata-service.test.ts. The fakes and the harness are in `support` (shared with the
// other metadata service tests); the later describe blocks are in the other submodules.
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use playout_shared::types::{
    ArtKind, Game, GameMetadataStatus, MediaKind, MetadataCandidate, MetadataProgressStatus,
    PlayOutEvent, PlayOutEventName, ScraperId, SourceId,
};
use serde_json::{json, Value};

use super::metadata_service::{
    errored_retry_delay_ms, failed_recently, failed_retry_delay_ms, FAILED_RETRY_BASE_MS,
    FAILED_RETRY_ERROR_MAX_MS, FAILED_RETRY_ERROR_MS, FAILED_RETRY_MAX_MS, USER_MATCH_SOURCE,
};
use super::test_helpers::fake_game;
use super::types::{EnqueueOptions, MediaPolicy};

pub(super) mod support;

mod console_match;
mod cover_lane;
mod hltb_lookups;
mod same_title;

use support::*;

const PORTAL: &str = "steam:620";
const HADES: &str = "epic:hades";

fn force() -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        force: Some(true),
        ..Default::default()
    })
}

fn retry_failed() -> Option<EnqueueOptions> {
    Some(EnqueueOptions {
        retry_failed: Some(true),
        ..Default::default()
    })
}

// describe('enqueue: text merge priority')

#[tokio::test]
async fn lets_the_store_scraper_win_and_later_scrapers_fill_the_gaps() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({
            "title": "Portal 2",
            "metadata": {
                "description": "from steam",
                "releaseDate": "2011-04-18",
                "developers": [],
                "sources": { "steam": "620" }
            }
        }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .gives(json!({
            "metadata": {
                "description": "from igdb",
                "developers": ["Valve"],
                "genres": ["Puzzle"],
                "sources": { "igdb": "1020" }
            }
        }))
        .arc();
    let tgdb = FakeScraper::new(ScraperId::Thegamesdb)
        .candidates(|_, _| Vec::new())
        .arc();
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .candidates(|_, _| Vec::new())
        .arc();
    h.no_hltb(&[ScraperId::Steamgriddb]);
    h.create(&[&steam, &igdb, &tgdb, &sgdb], Extras::default())
        .enqueue(&ids(&[PORTAL]), None);
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Pending);
    assert_match(
        &h.progress.lock()[0],
        json!({ "gameId": PORTAL, "status": "pending", "remaining": 1 }),
    );

    h.until_finished(1).await;
    let game = h.game(PORTAL);
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_match(
        &game.metadata,
        json!({
            "description": "from steam",
            "releaseDate": "2011-04-18",
            "developers": ["Valve"],
            "genres": ["Puzzle"],
            "sources": { "steam": "620", "igdb": "1020" }
        }),
    );
    assert_match(
        &h.finished()[0],
        json!({ "gameId": PORTAL, "status": "done", "remaining": 0, "message": "Portal 2" }),
    );
    assert_eq!((steam.searches(), steam.fetches()), (1, 1));
    assert_eq!((igdb.searches(), igdb.fetches()), (1, 1));
    assert_eq!((tgdb.searches(), tgdb.fetches()), (1, 0));
}

#[tokio::test]
async fn uses_the_store_scraper_only_for_its_own_games_and_screenscraper_only_for_roms() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    let rom_id = h.scan(SourceId::Rom, &[rom_game()]).remove(0);
    let record = |id: ScraperId| {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let games = Arc::clone(&seen);
        let scraper = FakeScraper::new(id)
            .candidates(move |game, _| {
                games.lock().push(game.id.clone());
                vec![found(id, "x", &game.title)]
            })
            .gives(json!({ "metadata": { "description": format!("from {id}") } }))
            .arc();
        (scraper, seen)
    };
    let (steam, seen_steam) = record(ScraperId::Steam);
    let (gog, seen_gog) = record(ScraperId::Gog);
    let (ss, seen_ss) = record(ScraperId::Screenscraper);
    let (igdb, seen_igdb) = record(ScraperId::Igdb);
    h.no_hltb(&[]);
    h.create(&[&steam, &gog, &ss, &igdb], Extras::default())
        .enqueue(&ids(&[PORTAL, HADES, &rom_id]), None);
    h.until_finished(3).await;
    assert_eq!(*seen_steam.lock(), [PORTAL]);
    assert!(seen_gog.lock().is_empty());
    assert_eq!(*seen_ss.lock(), [rom_id.as_str()]);
    assert_eq!(
        sorted(seen_igdb.lock().clone()),
        sorted(ids(&[HADES, &rom_id, PORTAL]))
    );
    let description = |id: &str| h.game(id).metadata.description;
    assert_eq!(description(PORTAL).as_deref(), Some("from steam"));
    assert_eq!(description(HADES).as_deref(), Some("from igdb"));
    assert_eq!(description(&rom_id).as_deref(), Some("from screenscraper"));
    assert_eq!(sorted(h.finished().iter().map(|p| p.remaining)), [0, 1, 2]);
}

#[tokio::test]
async fn skips_unconfigured_scrapers_logs_failing_ones_and_marks_games_with_nothing_found_as_failed(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "metadata": { "description": "from steam" } }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb).configured(|| false).arc();
    let tgdb = FakeScraper::new(ScraperId::Thegamesdb)
        .search_error("TheGamesDB: monthly allowance exhausted")
        .arc();
    h.no_hltb(&[ScraperId::Igdb, ScraperId::Thegamesdb]);
    h.create(&[&steam, &igdb, &tgdb], Extras::default())
        .enqueue(&ids(&[PORTAL, HADES]), None);
    h.until_finished(2).await;
    assert_eq!(igdb.searches(), 0);
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);
    // Nothing but the record of the run (the automatic enqueues' backoff reads it): TheGamesDB did not answer, so
    // it is not counted as a miss.
    assert_same(
        &h.game(HADES).metadata,
        json!({
            "scrapeMissed": { "at": ANY, "count": 0, "errors": 1 },
            // The run ended without a cover: remembered for the art retries' back-off.
            "coverMissing": { "at": ANY, "count": 1 },
            "updatedAt": ANY
        }),
    );
    let finished = h.finished();
    let hades = finished.iter().find(|p| p.game_id == HADES);
    assert_eq!(
        hades.map(|p| p.status),
        Some(MetadataProgressStatus::Failed)
    );
}

// describe('enqueue: failed games')

#[test]
fn doubles_the_retry_delay_per_consecutive_miss_up_to_the_cap() {
    assert_eq!(failed_retry_delay_ms(1), FAILED_RETRY_BASE_MS);
    assert_eq!(failed_retry_delay_ms(2), 2 * FAILED_RETRY_BASE_MS);
    assert_eq!(failed_retry_delay_ms(4), 8 * FAILED_RETRY_BASE_MS);
    assert_eq!(failed_retry_delay_ms(0), FAILED_RETRY_BASE_MS);
    assert_eq!(failed_retry_delay_ms(5000), FAILED_RETRY_MAX_MS);
}

#[test]
fn reads_a_miss_as_recent_only_for_a_failed_game_inside_its_delay() {
    let now = parse_ms("2026-01-02T00:00:00Z");
    let at = |ms_ago: i64| iso(now - ms_ago);
    let game = |status: GameMetadataStatus, scrape_missed: Value| -> Game {
        let mut game = fake_game(SourceId::Steam, "1", None);
        game.metadata_status = status;
        game.metadata.scrape_missed =
            serde_json::from_value(scrape_missed).expect("a valid record");
        game
    };
    let failed = |ms_ago: i64, count: i64| {
        game(
            GameMetadataStatus::Failed,
            json!({ "at": at(ms_ago), "count": count }),
        )
    };
    let errored = |ms_ago: i64, count: i64, errors: i64| {
        game(
            GameMetadataStatus::Failed,
            json!({ "at": at(ms_ago), "count": count, "errors": errors }),
        )
    };
    let recent = |game: &Game| failed_recently(game, Some(now));
    // A run with a scraper that did not answer holds the game back briefly, whatever the misses before it.
    assert_eq!(errored_retry_delay_ms(1), FAILED_RETRY_ERROR_MS);
    assert_eq!(errored_retry_delay_ms(2), 2 * FAILED_RETRY_ERROR_MS);
    assert_eq!(errored_retry_delay_ms(5000), FAILED_RETRY_ERROR_MAX_MS);
    assert!(recent(&errored(60_000, 6, 1)));
    assert!(!recent(&errored(FAILED_RETRY_ERROR_MS, 6, 1)));
    assert!(recent(&errored(FAILED_RETRY_ERROR_MS, 0, 2)));
    assert!(recent(&failed(60_000, 1)));
    assert!(!recent(&failed(FAILED_RETRY_BASE_MS, 1)));
    assert!(recent(&failed(FAILED_RETRY_BASE_MS, 2)));
    // No record (failed before this was tracked), another status, a clock set back, a broken timestamp.
    assert!(!recent(&game(GameMetadataStatus::Failed, Value::Null)));
    assert!(!recent(&game(
        GameMetadataStatus::None,
        json!({ "at": at(60_000), "count": 1 })
    )));
    assert!(!recent(&failed(-60_000, 1)));
    assert!(!recent(&game(
        GameMetadataStatus::Failed,
        json!({ "at": "soon", "count": 1 })
    )));
}

#[tokio::test]
async fn an_automatic_enqueue_leaves_a_recently_failed_game_alone_a_user_request_and_an_elapsed_delay_run_it(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Epic, &[epic_game()]);
    let matches = Arc::new(AtomicBool::new(false));
    let on = Arc::clone(&matches);
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .candidates(move |game, _| {
            if on.load(Ordering::SeqCst) {
                vec![found(ScraperId::Igdb, "igdb-1", &game.title)]
            } else {
                Vec::new()
            }
        })
        .gives(json!({ "metadata": { "description": "found at last" } }))
        .arc();
    h.no_hltb(&[]);
    let cache = FakeImageCache::failing(|url| url.contains("gone"));
    let svc = h.create(
        &[&igdb],
        Extras {
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(1).await;
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);
    assert_same(
        &h.game(HADES).metadata.scrape_missed,
        json!({ "at": ANY, "count": 1 }),
    );
    let searches = igdb.searches();
    assert!(searches > 0);

    // What a scan or an import does on every launch: the same id again, nothing forced.
    let events = h.progress_len();
    svc.enqueue(&ids(&[HADES]), None);
    svc.enqueue(
        &ids(&[HADES]),
        Some(EnqueueOptions {
            seeds: Some(Vec::new()),
            ..Default::default()
        }),
    );
    sleep_ms(60).await;
    assert_eq!(igdb.searches(), searches);
    assert_eq!(h.progress_len(), events);
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);

    // The user's "refresh missing" runs it at once; a second miss in a row is counted.
    let missed = || h.game(HADES).metadata.scrape_missed.map(|m| m.count);
    svc.enqueue(&ids(&[HADES]), retry_failed());
    h.until_finished(2).await;
    assert!(igdb.searches() > searches);
    assert_eq!(missed(), Some(2));

    // A seed for it is still consumed inside the delay, without asking the scrapers when it lands nothing.
    let again = igdb.searches();
    svc.enqueue(
        &ids(&[HADES]),
        Some(EnqueueOptions {
            seeds: Some(vec![seed_url(
                HADES,
                ArtKind::Cover,
                "https://cdn.example/gone.jpg",
            )]),
            ..Default::default()
        }),
    );
    h.until_finished(3).await;
    assert_eq!(cache.urls(), ["https://cdn.example/gone.jpg"]);
    assert_eq!(igdb.searches(), again);
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);
    assert_eq!(missed(), Some(2));

    // Once the delay is over the automatic enqueue tries again, and a find forgets the misses.
    h.overwrite(
        HADES,
        json!({
            "metadata": {
                "scrapeMissed": { "at": iso_ago(failed_retry_delay_ms(2) + 1000), "count": 2 }
            }
        }),
    );
    matches.store(true, Ordering::SeqCst);
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(4).await;
    assert!(igdb.searches() > again);
    assert_eq!(h.status(HADES), GameMetadataStatus::Done);
    assert_eq!(missed(), None);
}

#[tokio::test]
async fn a_seed_that_lands_art_on_a_recently_failed_game_sends_it_through_the_full_lane_once_it_ends_done(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Epic, &[epic_game()]);
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .candidates(|_, _| Vec::new())
        .arc();
    h.no_hltb(&[]);
    let svc = h.create(&[&igdb], Extras::default());
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(1).await;
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);
    let searches = igdb.searches();

    // The next import brings a cover for it: no automatic enqueue would name the game again once it has one.
    svc.enqueue(
        &ids(&[HADES]),
        Some(EnqueueOptions {
            seeds: Some(vec![seed_url(
                HADES,
                ArtKind::Cover,
                "https://cdn.example/hades.jpg",
            )]),
            ..Default::default()
        }),
    );
    h.until_finished(2).await;
    let game = h.game(HADES);
    assert!(game.media.cover.is_some());
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(game.metadata.scrape_missed, None);
    assert_match(
        &h.finished()[1],
        json!({ "gameId": HADES, "status": "done", "lane": "full" }),
    );
    // The text sources were asked once more (the full lane ran), and only once: the game is settled now.
    let after = igdb.searches();
    assert!(after > searches);
    svc.enqueue(&ids(&[HADES]), None);
    sleep_ms(60).await;
    assert_eq!(igdb.searches(), after);
}

#[tokio::test]
async fn a_run_in_which_a_scraper_did_not_answer_is_not_counted_as_a_miss_and_is_retried_after_a_short_delay(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Epic, &[epic_game()]);
    // The PC is offline (or the source is down) during the scan, then back.
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .search_error("getaddrinfo ENOTFOUND api.igdb.com")
        .gives(json!({ "metadata": { "description": "found once online" } }))
        .arc();
    h.no_hltb(&[]);
    let svc = h.create(&[&igdb], Extras::default());
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(1).await;
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);
    assert_same(
        &h.game(HADES).metadata.scrape_missed,
        json!({ "at": ANY, "count": 0, "errors": 1 }),
    );

    // Bounded all the same: the very next scan does not run the chain again.
    let searches = igdb.searches();
    svc.enqueue(&ids(&[HADES]), None);
    sleep_ms(60).await;
    assert_eq!(igdb.searches(), searches);

    // Long before a real miss's hour is over, an automatic enqueue tries again.
    h.overwrite(
        HADES,
        json!({
            "metadata": {
                "scrapeMissed": {
                    "at": iso_ago(FAILED_RETRY_ERROR_MS + 1000),
                    "count": 0,
                    "errors": 1
                }
            }
        }),
    );
    igdb.set_search_error(None);
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(2).await;
    let game = h.game(HADES);
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(
        game.metadata.description.as_deref(),
        Some("found once online")
    );
    assert_eq!(game.metadata.scrape_missed, None);
}

// describe('enqueue: artwork')

#[tokio::test]
async fn takes_each_kind_from_the_first_scraper_in_art_priority_that_has_it_and_falls_through_on_download_failures(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    // A hook of its own makes the policy equal to itself only.
    let policy = MediaPolicy {
        on_network_error: Some(Arc::new(|_, _| {})),
        ..Default::default()
    };
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .gives(json!({
            "metadata": { "sources": { "steamgriddb": "5250" } },
            "media": {
                "cover": "https://sgdb/cover.png",
                "logo": "https://sgdb/logo.png",
                "icon": "https://sgdb/icon.png"
            }
        }))
        .media_policy(policy.clone())
        .arc();
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({
            "metadata": { "description": "d" },
            "media": {
                "cover": "https://steam/cover.jpg",
                "hero": "https://steam/hero.jpg",
                "logo": "https://steam/logo.png",
                "screenshots": [
                    "https://steam/s1.jpg",
                    "https://steam/s2.jpg",
                    "https://steam/s3.jpg",
                    "https://steam/s4.jpg",
                    "https://steam/s5.jpg"
                ]
            }
        }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .gives(json!({
            "media": { "hero": "https://igdb/hero.jpg", "screenshots": ["https://igdb/s1.jpg"] }
        }))
        .arc();
    let cache = FakeImageCache::failing(|url| url == "https://sgdb/logo.png");
    h.no_hltb(&[ScraperId::Steamgriddb, ScraperId::Steam, ScraperId::Igdb]);
    h.create(
        &[&steam, &igdb, &sgdb],
        Extras {
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    )
    .enqueue(&ids(&[PORTAL]), None);
    h.until_finished(1).await;
    let game = h.game(PORTAL);
    assert_same(
        &game.media,
        json!({
            "cover": "media://cache/steam_620/cover.jpg?v=1",
            "hero": "media://cache/steam_620/hero.jpg?v=1",
            "logo": "media://cache/steam_620/logo.jpg?v=1",
            "icon": "media://cache/steam_620/icon.jpg?v=1",
            "screenshots": [
                "media://cache/steam_620/screenshot-0.jpg?v=1",
                "media://cache/steam_620/screenshot-1.jpg?v=1",
                "media://cache/steam_620/screenshot-2.jpg?v=1",
                "media://cache/steam_620/screenshot-3.jpg?v=1"
            ]
        }),
    );
    assert_eq!(
        cache.urls(),
        [
            "https://sgdb/cover.png",
            "https://steam/hero.jpg",
            "https://sgdb/logo.png",
            "https://steam/logo.png",
            "https://sgdb/icon.png",
            "https://steam/s1.jpg",
            "https://steam/s2.jpg",
            "https://steam/s3.jpg",
            "https://steam/s4.jpg"
        ]
    );
    assert_same(
        &game.metadata.sources,
        json!({
            "steamgriddb": "5250",
            "art:cover": "steamgriddb",
            "art:hero": "steam",
            "art:logo": "steam",
            "art:icon": "steamgriddb"
        }),
    );
    // A scraper's media policy (ScreenScraper's thread gate) travels with each of its downloads, and only those.
    for imported in cache.imports.lock().iter() {
        let expected = imported
            .url
            .starts_with("https://sgdb/")
            .then(|| policy.clone());
        assert_eq!(imported.policy, expected, "{}", imported.url);
    }
    // Each scraper is searched/fetched at most once per game even though it serves several kinds; IGDB was
    // consulted once by the text pass and the art pass reused that result instead of reaching it again.
    assert_eq!((sgdb.searches(), sgdb.fetches()), (1, 1));
    assert_eq!((steam.searches(), steam.fetches()), (1, 1));
    assert_eq!((igdb.searches(), igdb.fetches()), (1, 1));
}

#[tokio::test]
async fn keeps_existing_and_custom_art_unless_forced() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.update_user(
        PORTAL,
        json!({ "customMedia": { "cover": "C:\\art\\cover.png" } }),
    );
    h.library.set_media(
        PORTAL,
        MediaKind::Cover,
        Some("media://cache/steam_620/cover.png?v=custom"),
    );
    h.library.set_media(
        PORTAL,
        MediaKind::Hero,
        Some("media://cache/steam_620/hero.jpg?v=old"),
    );
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({
            "metadata": { "description": "d" },
            "media": {
                "cover": "https://steam/cover.jpg",
                "hero": "https://steam/hero.jpg",
                "logo": "https://steam/logo.png"
            }
        }))
        .arc();
    let cache = FakeImageCache::new();
    h.no_hltb(&[ScraperId::Steam]);
    let svc = h.create(
        &[&steam],
        Extras {
            image_cache: Some(cache.clone()),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL]), None);
    h.until_finished(1).await;
    assert_eq!(cache.urls(), ["https://steam/logo.png"]);
    assert_same(
        &h.game(PORTAL).media,
        json!({
            "cover": "media://cache/steam_620/cover.png?v=custom",
            "hero": "media://cache/steam_620/hero.jpg?v=old",
            "logo": "media://cache/steam_620/logo.jpg?v=1"
        }),
    );

    svc.enqueue(&ids(&[PORTAL]), force());
    h.until_finished(2).await;
    assert_eq!(
        cache.urls(),
        [
            "https://steam/logo.png",
            "https://steam/hero.jpg",
            "https://steam/logo.png"
        ]
    );
    let media = h.game(PORTAL).media;
    assert_eq!(
        media.cover.as_deref(),
        Some("media://cache/steam_620/cover.png?v=custom")
    );
    assert_eq!(
        media.hero.as_deref(),
        Some("media://cache/steam_620/hero.jpg?v=1")
    );
}

// describe('enqueue: queue behaviour')

#[tokio::test]
async fn dedupes_ids_skips_done_games_unless_forced_and_runs_at_most_three_games_at_a_time() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[
            scanned(json!({})),
            steam_scan(440, "Team Fortress 2"),
            steam_scan(570, "Dota 2"),
        ],
    );
    h.scan(SourceId::Epic, &[epic_game()]);
    let steam = FakeScraper::new(ScraperId::Steam)
        .delay(40)
        .gives(json!({ "metadata": { "description": "v1" } }))
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .delay(40)
        .gives(json!({ "metadata": { "description": "igdb", "developers": ["Supergiant"] } }))
        .arc();
    h.no_hltb(&[]);
    let svc = h.create(&[&steam, &igdb], Extras::default());
    svc.enqueue(&ids(&[PORTAL, "steam:440", PORTAL, "nope:1"]), None);
    assert_match(
        &h.last_progress(),
        json!({ "status": "pending", "remaining": 2, "coverLane": 2, "fullLane": 2 }),
    );
    svc.enqueue(&ids(&["steam:440", "steam:570", HADES]), None);
    assert_match(
        &h.last_progress(),
        json!({ "status": "pending", "remaining": 4, "queued": 4 }),
    );
    h.until_finished(4).await;
    assert_eq!(max_concurrent(), 3);
    assert_eq!(steam.searches(), 3);
    assert_eq!(igdb.searches(), 4);
    assert_eq!(
        sorted(h.finished().into_iter().map(|p| p.game_id)),
        [HADES, "steam:440", "steam:570", PORTAL]
    );

    let searches = steam.searches();
    let events = h.progress_len();
    svc.enqueue(&ids(&[PORTAL]), None);
    sleep_ms(60).await;
    assert_eq!(steam.searches(), searches);
    assert_eq!(h.progress_len(), events);

    // A forced run lets the first text scraper overwrite what the previous run stored.
    h.overwrite(PORTAL, json!({ "metadata": { "description": "stale" } }));
    svc.enqueue(&ids(&[PORTAL]), force());
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Pending);
    h.until_finished(5).await;
    let metadata = h.game(PORTAL).metadata;
    assert_eq!(metadata.description.as_deref(), Some("v1"));
    assert_eq!(metadata.developers, Some(ids(&["Supergiant"])));
}

#[tokio::test]
async fn stops_after_dispose() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[
            scanned(json!({})),
            steam_scan(440, "TF2"),
            steam_scan(570, "Dota"),
        ],
    );
    h.scan(SourceId::Epic, &[epic_game()]);
    let slow_steam = || {
        FakeScraper::new(ScraperId::Steam)
            .delay(30)
            .gives(json!({ "metadata": { "description": "d" } }))
            .arc()
    };
    let steam = slow_steam();
    h.no_hltb(&[]);
    let svc = h.create(
        &[&steam],
        Extras {
            local_art: Some(FakeLocalArt::slow(40)),
            ..Default::default()
        },
    );
    let three = [PORTAL, "steam:440", "steam:570"];
    svc.enqueue(&ids(&three), None);
    // Disposed while the cover lane still runs: nothing reached the full lane, so every game stays 'pending' (the
    // next start's resume pass finishes the import) and no job starts afterwards.
    svc.dispose();
    for id in three {
        assert_eq!(h.status(id), GameMetadataStatus::Pending, "{id}");
    }
    sleep_ms(100).await;
    assert_eq!(steam.searches(), 0);
    assert_eq!(h.finished().len(), 0);

    // Disposed while the full lane runs: the games in flight keep 'pending' (a quit kills them mid-way; the resume
    // pass handles that); the one that never started stays 'pending' too.
    let steam2 = slow_steam();
    let svc2 = h.create(&[&steam2], Extras::default());
    svc2.enqueue(&ids(&[PORTAL, "steam:440", "steam:570", HADES]), None);
    h.until(|| steam2.searches() == 3).await;
    svc2.dispose();
    for id in [PORTAL, "steam:440", "steam:570", HADES] {
        assert_eq!(h.status(id), GameMetadataStatus::Pending, "{id}");
    }
    sleep_ms(150).await;
    assert_eq!(h.finished().len(), 3);
    svc2.enqueue(&ids(&[HADES]), None);
    sleep_ms(60).await;
    assert_eq!(h.finished().len(), 3);
}

#[tokio::test]
async fn re_runs_a_game_whose_forced_refresh_arrived_while_it_was_being_processed() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let version = Arc::new(Mutex::new("v1"));
    let now = Arc::clone(&version);
    let steam = FakeScraper::new(ScraperId::Steam)
        .delay(30)
        .result(move |_, _| scraped(json!({ "metadata": { "description": *now.lock() } })))
        .arc();
    h.no_hltb(&[]);
    let svc = h.create(&[&steam], Extras::default());
    svc.enqueue(&ids(&[PORTAL]), None);
    // The game is in the full lane now (clearing custom art and the detail page's Refresh button both do this).
    h.until(|| steam.searches() == 1).await;
    svc.enqueue(&ids(&[PORTAL]), force());
    svc.enqueue(&ids(&[PORTAL]), None);
    // Something changes while the first run is still going; the re-run must see it.
    let _ = h
        .events
        .on(PlayOutEventName::MetadataProgress, move |event| {
            if let PlayOutEvent::MetadataProgress(p) = event {
                if p.status == MetadataProgressStatus::Done {
                    *version.lock() = "v2";
                }
            }
        });
    h.until_finished(2).await;
    assert_eq!(steam.searches(), 2);
    let remaining: Vec<i64> = h.finished().iter().map(|p| p.remaining).collect();
    assert_eq!(remaining, [1, 0]);
    let game = h.game(PORTAL);
    assert_eq!(game.metadata.description.as_deref(), Some("v2"));
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    sleep_ms(60).await;
    assert_eq!(steam.searches(), 2);
}

#[tokio::test]
async fn resumes_games_left_pending_by_a_previous_run_resetting_them_when_auto_scrape_is_off() {
    let h = Harness::new().await;
    h.scan(
        SourceId::Steam,
        &[scanned(json!({})), steam_scan(440, "TF2")],
    );
    h.apply(PORTAL, json!({ "status": "pending" }));
    // With its cover: a cover-less done game would also be retried (art only) by the resume pass.
    h.apply(
        "steam:440",
        json!({ "status": "done", "media": { "cover": "media://440.jpg" } }),
    );
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "metadata": { "description": "d" } }))
        .arc();
    h.no_hltb(&[]);
    h.patch_settings(|s| s.scrapers.auto_scrape = false);
    let resuming = || Extras {
        resume_delay_ms: Some(20),
        ..Default::default()
    };
    let first = h.create(&[&steam], resuming());
    h.until(|| h.status(PORTAL) == GameMetadataStatus::None)
        .await;
    assert_eq!(steam.searches(), 0);
    assert_eq!(h.status("steam:440"), GameMetadataStatus::Done);
    first.dispose();

    h.apply(PORTAL, json!({ "status": "pending" }));
    h.patch_settings(|s| s.scrapers.auto_scrape = true);
    h.create(&[&steam], resuming());
    h.until_finished(1).await;
    assert_eq!(steam.searches(), 1);
    assert_eq!(h.status(PORTAL), GameMetadataStatus::Done);
    assert_eq!(h.status("steam:440"), GameMetadataStatus::Done);
}

// describe('HowLongToBeat')

#[tokio::test]
async fn fills_hltb_with_the_scraped_title_and_year_when_enabled() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let lookups: Arc<Mutex<Vec<(String, Option<i64>)>>> = Arc::default();
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({ "title": "Portal 2", "metadata": { "releaseDate": "2011-04-18" } }))
        .arc();
    h.patch_settings(|s| s.scrapers.art_priority = Vec::new());
    let asked = Arc::clone(&lookups);
    let svc = h.create(
        &[&steam],
        Extras {
            hltb: Some(hltb(move |title, year, _| {
                asked.lock().push((title.to_string(), year));
                Some(json!({ "main": 8.6, "extra": 13.8 }))
            })),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[PORTAL]), None);
    h.until_finished(1).await;
    let portal_2 = ("Portal 2".to_string(), Some(2011));
    assert_eq!(*lookups.lock(), [portal_2.clone()]);
    assert_match(
        &h.game(PORTAL).metadata.hltb,
        json!({ "main": 8.6, "extra": 13.8, "updatedAt": ANY }),
    );

    // Not repeated unless forced; the user's title override is what gets looked up.
    h.update_user(PORTAL, json!({ "titleOverride": "Portal Two" }));
    svc.enqueue(&ids(&[PORTAL]), force());
    h.until_finished(2).await;
    assert_eq!(
        *lookups.lock(),
        [portal_2, ("Portal Two".to_string(), Some(2011))]
    );
}

#[tokio::test]
async fn is_skipped_when_disabled_and_counts_as_a_find_on_its_own() {
    let h = Harness::new().await;
    h.scan(SourceId::Epic, &[epic_game()]);
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .candidates(|_, _| Vec::new())
        .arc();
    let calls = Arc::new(AtomicUsize::new(0));
    h.no_hltb(&[]);
    let counted = Arc::clone(&calls);
    let svc = h.create(
        &[&igdb],
        Extras {
            hltb: Some(hltb(move |_, _, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(json!({ "main": 20 }))
            })),
            ..Default::default()
        },
    );
    svc.enqueue(&ids(&[HADES]), None);
    h.until_finished(1).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(h.status(HADES), GameMetadataStatus::Failed);

    h.patch_settings(|s| s.scrapers.hltb.enabled = true);
    // Failed a moment ago: only a request by the user runs it again this soon.
    svc.enqueue(&ids(&[HADES]), retry_failed());
    h.until_finished(2).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.status(HADES), GameMetadataStatus::Done);
    assert_eq!(
        h.game(HADES).metadata.hltb.and_then(|times| times.main),
        Some(20.0)
    );
}

// describe('search and apply')

#[tokio::test]
async fn merges_up_to_eight_candidates_per_configured_scraper_and_tags_them() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let many = |id: ScraperId| -> Vec<MetadataCandidate> {
        (0..10)
            .map(|i| found(ScraperId::Hltb, &format!("{id}-{i}"), &format!("{id} {i}")))
            .collect()
    };
    let steam = FakeScraper::new(ScraperId::Steam)
        .candidates(|_, query| match query.filter(|q| !q.is_empty()) {
            Some(_) => Vec::new(),
            None => vec![found(ScraperId::Steam, "620", "Portal 2")],
        })
        .arc();
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .candidates(move |_, _| many(ScraperId::Igdb))
        .arc();
    let sgdb = FakeScraper::new(ScraperId::Steamgriddb)
        .candidates(move |_, _| many(ScraperId::Steamgriddb))
        .arc();
    let tgdb = FakeScraper::new(ScraperId::Thegamesdb)
        .search_error("TheGamesDB: invalid API key")
        .arc();
    let ss = FakeScraper::new(ScraperId::Screenscraper)
        .configured(|| false)
        .arc();
    let svc = h.create(&[&steam, &igdb, &sgdb, &tgdb, &ss], Extras::default());
    let candidates = svc.search(PORTAL, "portal 2").await.expect("candidates");
    assert_eq!(candidates.len(), 16);
    let scrapers: Vec<ScraperId> = candidates.iter().map(|c| c.scraper).collect();
    assert_eq!(
        scrapers,
        [[ScraperId::Igdb; 8], [ScraperId::Steamgriddb; 8]].concat()
    );
    assert_same(
        &candidates[0],
        json!({ "scraper": "igdb", "externalId": "igdb-0", "title": "igdb 0" }),
    );
    assert_eq!(igdb.calls.lock().queries, [Some("portal 2".to_string())]);
    assert_eq!(ss.searches(), 0);
    let err = svc.search("missing:1", "x").await.expect_err("refused");
    assert!(err.to_string().contains("Unknown game"), "{err}");
}

#[tokio::test]
async fn applies_a_chosen_candidate_with_overwrite_drops_the_previous_art_then_completes_it_from_the_chain(
) {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    // A previous automatic match (wrong game) supplied cover, icon and screenshots; the logo is the user's own.
    h.update_user(
        PORTAL,
        json!({ "customMedia": { "logo": "C:\\art\\logo.png" } }),
    );
    h.library.set_media(
        PORTAL,
        MediaKind::Logo,
        Some("media://cache/steam_620/logo.png?v=custom"),
    );
    h.apply(
        PORTAL,
        json!({
            "metadata": {
                "description": "old",
                "developers": ["Old Dev"],
                "sources": { "steamgriddb": "WRONG" }
            },
            "media": {
                "cover": "media://cache/steam_620/cover.jpg?v=old",
                "icon": "media://cache/steam_620/icon.png?v=old",
                "screenshots": ["media://cache/steam_620/screenshot-0.jpg?v=old"]
            },
            "status": "done"
        }),
    );
    let igdb = FakeScraper::new(ScraperId::Igdb)
        .result(|_, c| {
            scraped(json!({
                "title": format!("Portal 2 ({})", c.external_id),
                "metadata": {
                    "description": "new",
                    "genres": ["Puzzle"],
                    "sources": { "igdb": c.external_id }
                },
                "media": { "cover": "https://igdb/cover.jpg" }
            }))
        })
        .arc();
    let steam = FakeScraper::new(ScraperId::Steam)
        .gives(json!({
            "metadata": { "description": "steam" },
            "media": { "hero": "https://steam/hero.jpg", "cover": "https://steam/cover.jpg" }
        }))
        .arc();
    let cache = FakeImageCache::new();
    let lookups: Arc<Mutex<Vec<String>>> = Arc::default();
    h.patch_settings(|s| s.scrapers.art_priority = vec![ScraperId::Steam, ScraperId::Igdb]);
    let asked = Arc::clone(&lookups);
    let svc = h.create(
        &[&steam, &igdb],
        Extras {
            image_cache: Some(cache.clone()),
            hltb: Some(hltb(move |title, _, _| {
                asked.lock().push(title.to_string());
                Some(json!({ "main": 9 }))
            })),
            ..Default::default()
        },
    );
    let chosen = found(ScraperId::Igdb, "1020", "Portal 2");
    let game = svc.apply(PORTAL, chosen.clone()).await.expect("applied");
    assert_eq!(igdb.calls.lock().fetched, [chosen]);
    assert_eq!(igdb.searches(), 0);
    assert_eq!(game.title, "Portal 2 (1020)");
    // The previous match's steamgriddb id is gone: a user-chosen match replaces `sources` instead of merging.
    assert_match(
        &game.metadata,
        json!({
            "description": "new",
            "developers": ["Old Dev"],
            "genres": ["Puzzle"],
            "hltb": { "main": 9 }
        }),
    );
    assert_same(
        &game.metadata.sources,
        json!({
            "igdb": "1020",
            // The user's pick: never re-checked.
            (USER_MATCH_SOURCE): "igdb",
            "art:cover": "igdb",
            "art:hero": "steam"
        }),
    );
    // The chosen source's cover replaces the old one, the chain fills the hero for the corrected title, the
    // old match's icon and screenshots are gone (nothing supplies them any more) and custom art is untouched.
    assert_same(
        &game.media,
        json!({
            "cover": "media://cache/steam_620/cover.jpg?v=1",
            "hero": "media://cache/steam_620/hero.jpg?v=1",
            "logo": "media://cache/steam_620/logo.png?v=custom",
            "screenshots": []
        }),
    );
    assert_eq!(
        cache.urls(),
        ["https://igdb/cover.jpg", "https://steam/hero.jpg"]
    );
    assert_eq!(
        *cache.removed.lock(),
        [
            (PORTAL.to_string(), Some(MediaKind::Icon)),
            (PORTAL.to_string(), Some(MediaKind::Screenshot))
        ]
    );
    assert_eq!(game.metadata_status, GameMetadataStatus::Done);
    assert_eq!(*lookups.lock(), ["Portal 2 (1020)"]);

    let err = svc
        .apply(PORTAL, found(ScraperId::Hltb, "7231", "Portal 2"))
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("Unknown metadata source"), "{err}");
    let broken = FakeScraper::new(ScraperId::Thegamesdb)
        .fetch_error("TheGamesDB: monthly allowance exhausted")
        .arc();
    let svc2 = h.create(&[&broken], Extras::default());
    let err = svc2
        .apply(PORTAL, found(ScraperId::Thegamesdb, "1", "x"))
        .await
        .expect_err("refused");
    assert!(
        err.to_string()
            .contains("thegamesdb: TheGamesDB: monthly allowance exhausted"),
        "{err}"
    );
}

// describe('live Steam data')

#[tokio::test]
async fn refreshes_current_players_at_most_every_ten_minutes() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.scan(SourceId::Epic, &[epic_game()]);
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let svc = h.create(
        &[],
        Extras {
            players: Some(players(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(1796)
            })),
            ..Default::default()
        },
    );
    svc.refresh_live(PORTAL).await.expect("refreshed");
    svc.refresh_live(PORTAL).await.expect("refreshed");
    svc.refresh_live(HADES).await.expect("refreshed");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_match(
        &h.game(PORTAL).metadata.current_players,
        json!({ "count": 1796 }),
    );
    assert_eq!(h.game(HADES).metadata.current_players, None);
}

#[tokio::test]
async fn reads_the_all_time_peak_with_the_current_players_at_most_once_a_day() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    let asked = Arc::new(AtomicI64::new(0));
    let peaks = Arc::new(AtomicUsize::new(0));
    let counted_players = Arc::clone(&asked);
    let counted_peaks = Arc::clone(&peaks);
    let svc = h.create(
        &[],
        Extras {
            players: Some(players(move || {
                counted_players.fetch_add(1, Ordering::SeqCst);
                Some(1796)
            })),
            peak: Some(players(move || {
                counted_peaks.fetch_add(1, Ordering::SeqCst);
                Some(25642)
            })),
            ..Default::default()
        },
    );
    // PORT-NOTE: the TS test moved `Date`. Here the ten minutes run on tokio's clock, moved with `advance`, and the
    // peak's day is counted from its stored time by the wall clock, so that time is set back instead.
    tokio::time::pause();
    svc.refresh_live(PORTAL).await.expect("refreshed");
    assert_eq!(peaks.load(Ordering::SeqCst), 1);
    assert_match(
        &h.game(PORTAL).metadata.peak_players,
        json!({ "count": 25642 }),
    );
    let read_ms_ago = |ms: i64| {
        h.overwrite(
            PORTAL,
            json!({ "metadata": { "peakPlayers": { "count": 25642, "updatedAt": iso_ago(ms) } } }),
        );
    };
    const MINUTE: u64 = 60 * 1000;
    // Ten minutes later the current players are read again, the peak (read less than a day ago) is not.
    tokio::time::advance(Duration::from_millis(11 * MINUTE)).await;
    read_ms_ago(11 * MINUTE as i64);
    svc.refresh_live(PORTAL).await.expect("refreshed");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert_eq!(peaks.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_millis(25 * 60 * MINUTE)).await;
    read_ms_ago((25 * 60 + 11) * MINUTE as i64);
    svc.refresh_live(PORTAL).await.expect("refreshed");
    assert_eq!(peaks.load(Ordering::SeqCst), 2);
    tokio::time::resume();
}

#[tokio::test]
async fn keeps_the_last_peak_when_steamcharts_cannot_be_read() {
    let h = Harness::new().await;
    h.scan(SourceId::Steam, &[scanned(json!({}))]);
    h.overwrite(
        PORTAL,
        json!({
            "metadata": {
                "peakPlayers": { "count": 900, "updatedAt": "2020-01-01T00:00:00.000Z" }
            }
        }),
    );
    let svc = h.create(
        &[],
        Extras {
            players: Some(players(|| Some(12))),
            peak: Some(players(|| None)),
            ..Default::default()
        },
    );
    svc.refresh_live(PORTAL).await.expect("refreshed");
    let metadata = h.game(PORTAL).metadata;
    assert_eq!(metadata.peak_players.map(|p| p.count), Some(900));
    assert_eq!(metadata.current_players.map(|p| p.count), Some(12));
}
