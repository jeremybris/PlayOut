use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use parking_lot::Mutex;
use playout_shared::types::{
    Game, GameMetadata, GameMetadataSteamScreenshots, ScreenshotsProgress, SourceId,
    SteamScreenshot,
};
use serde_json::json;

use super::screenshot_mirror::{MirrorEntry, MirroredScreenshot, ScreenshotMirror};
use super::steam_screenshots::{
    create_steam_screenshots, merge_screenshot_list, screenshot_key, steam_screenshots_due,
    SteamScreenshotsDeps, SteamScreenshotsImageCache, SteamScreenshotsLibrary,
    SteamScreenshotsService, MIRROR_RELEASE_AFTER_MS, STEAM_SCREENSHOTS_TTL_MS,
};
use super::steam_store::SteamAppDetails;
use super::types::MediaPolicy;
use crate::logger::Logger;

/// 2026-11-10T12:00:00Z.
const NOW_ISO: &str = "2026-11-10T12:00:00.000Z";

fn now() -> i64 {
    chrono::DateTime::parse_from_rfc3339(NOW_ISO)
        .expect("a date")
        .timestamp_millis()
}

fn steam_game(app_id: i64, record: Option<GameMetadataSteamScreenshots>) -> Game {
    let mut game: Game = serde_json::from_value(json!({
        "id": format!("steam:{app_id}"),
        "source": "steam",
        "externalId": app_id.to_string(),
        "platformId": "steam",
        "title": format!("Game {app_id}"),
        "sortTitle": format!("game {app_id}"),
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("steam://rungameid/{app_id}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-01-01T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {}
    }))
    .expect("a game");
    game.metadata = GameMetadata {
        steam_screenshots: record,
        ..Default::default()
    };
    game
}

fn shot(thumbnail: &str, full: &str) -> SteamScreenshot {
    SteamScreenshot {
        thumbnail: thumbnail.to_string(),
        full: full.to_string(),
        ..Default::default()
    }
}

fn saved_shot(thumbnail: &str, full: &str, local: &str) -> SteamScreenshot {
    SteamScreenshot {
        local: Some(local.to_string()),
        ..shot(thumbnail, full)
    }
}

fn record(items: Vec<SteamScreenshot>, updated_at: &str) -> Option<GameMetadataSteamScreenshots> {
    Some(GameMetadataSteamScreenshots {
        items,
        updated_at: updated_at.to_string(),
    })
}

fn thumb_url(app_id: i64, i: usize) -> String {
    format!("https://cdn/{app_id}/ss_{i}.600x338.jpg?t=1")
}

fn full_url(app_id: i64, i: usize) -> String {
    format!("https://cdn/{app_id}/ss_{i}.1920x1080.jpg?t=1")
}

/// A store page with `n` screenshots.
fn page(app_id: i64, n: usize) -> SteamAppDetails {
    let screenshots: Vec<_> = (0..n)
        .map(|i| {
            json!({ "id": i, "path_thumbnail": thumb_url(app_id, i), "path_full": full_url(app_id, i) })
        })
        .collect();
    serde_json::from_value(json!({ "screenshots": screenshots })).expect("app details")
}

type Details =
    Arc<dyn Fn(i64) -> BoxFuture<'static, anyhow::Result<Option<SteamAppDetails>>> + Send + Sync>;
type Thumb =
    Arc<dyn Fn(String, Option<MediaPolicy>) -> BoxFuture<'static, Option<String>> + Send + Sync>;
type Games = Arc<Mutex<IndexMap<String, Game>>>;

#[derive(Default)]
struct Options {
    details: Option<Details>,
    thumb: Option<Thumb>,
    mirror: Option<Arc<dyn ScreenshotMirror>>,
}

struct FakeLibrary(Games);

impl SteamScreenshotsLibrary for FakeLibrary {
    fn games(&self) -> Vec<Game> {
        self.0.lock().values().cloned().collect()
    }

    fn get_game(&self, id: &str) -> Option<Game> {
        self.0.lock().get(id).cloned()
    }

    fn apply_steam_screenshots(&self, id: &str, record: GameMetadataSteamScreenshots) {
        self.0
            .lock()
            .get_mut(id)
            .expect("the game")
            .metadata
            .steam_screenshots = Some(record);
    }
}

#[derive(Clone)]
struct ThumbCall {
    url: String,
    image_only: bool,
}

struct FakeImageCache {
    thumb: Option<Thumb>,
    thumbs: Mutex<Vec<ThumbCall>>,
    pruned: Mutex<Vec<(String, HashSet<String>)>>,
    removed: Mutex<Vec<String>>,
}

#[async_trait]
impl SteamScreenshotsImageCache for FakeImageCache {
    async fn import_steam_thumbnail(
        &self,
        game_id: &str,
        key: &str,
        url: &str,
        policy: Option<&MediaPolicy>,
    ) -> Option<String> {
        self.thumbs.lock().push(ThumbCall {
            url: url.to_string(),
            image_only: policy.is_some_and(|p| p.image_only == Some(true)),
        });
        match &self.thumb {
            Some(thumb) => thumb(url.to_string(), policy.cloned()).await,
            None => Some(format!("media://cache/{game_id}/steam-thumb-{key}.jpg")),
        }
    }

    async fn prune_steam_thumbnails(
        &self,
        game_id: &str,
        keep: &HashSet<String>,
    ) -> anyhow::Result<()> {
        self.pruned.lock().push((game_id.to_string(), keep.clone()));
        Ok(())
    }

    async fn remove(&self, game_id: &str) -> anyhow::Result<()> {
        self.removed.lock().push(game_id.to_string());
        Ok(())
    }
}

struct Setup {
    service: SteamScreenshotsService,
    by_id: Games,
    progress: Arc<Mutex<Vec<ScreenshotsProgress>>>,
    details: Arc<Mutex<Vec<i64>>>,
    cache: Arc<FakeImageCache>,
    on_saved: Arc<Mutex<Vec<String>>>,
    peak: Arc<AtomicUsize>,
}

impl Setup {
    /// One pass, from the kick to its end.
    async fn pass(&self) {
        self.service.kick();
        self.service.idle().await;
    }

    fn items(&self, id: &str) -> Vec<SteamScreenshot> {
        self.by_id.lock()[id]
            .metadata
            .steam_screenshots
            .clone()
            .expect("a saved list")
            .items
    }

    fn details_calls(&self) -> Vec<i64> {
        self.details.lock().clone()
    }

    fn thumb_calls(&self) -> Vec<ThumbCall> {
        self.cache.thumbs.lock().clone()
    }

    fn urls(&self) -> Vec<String> {
        self.thumb_calls().into_iter().map(|c| c.url).collect()
    }
}

fn games_of(games: Vec<Game>) -> Games {
    Arc::new(Mutex::new(
        games.into_iter().map(|g| (g.id.clone(), g)).collect(),
    ))
}

fn setup(games: Vec<Game>, options: Options) -> Setup {
    setup_with(games_of(games), options)
}

fn setup_with(by_id: Games, options: Options) -> Setup {
    let progress = Arc::new(Mutex::new(Vec::new()));
    let details = Arc::new(Mutex::new(Vec::new()));
    let on_saved = Arc::new(Mutex::new(Vec::new()));
    let reading = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let cache = Arc::new(FakeImageCache {
        thumb: options.thumb,
        thumbs: Mutex::default(),
        pruned: Mutex::default(),
        removed: Mutex::default(),
    });
    let answer = options.details;
    let service = create_steam_screenshots(SteamScreenshotsDeps {
        library: Arc::new(FakeLibrary(by_id.clone())),
        image_cache: cache.clone(),
        emit: Arc::new({
            let progress = progress.clone();
            move |p| progress.lock().push(p)
        }),
        on_saved: Some(Arc::new({
            let on_saved = on_saved.clone();
            move |game_id: &str, _items| on_saved.lock().push(game_id.to_string())
        })),
        log: Logger::silent(),
        mirror: options.mirror,
        load_details: Some(Arc::new({
            let details = details.clone();
            let peak = peak.clone();
            move |app_id: i64| {
                details.lock().push(app_id);
                let reading = reading.clone();
                let peak = peak.clone();
                let answer = answer.clone();
                async move {
                    peak.fetch_max(reading.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    reading.fetch_sub(1, Ordering::SeqCst);
                    match answer {
                        Some(answer) => answer(app_id).await,
                        None => Ok(Some(page(app_id, 2))),
                    }
                }
                .boxed()
            }
        })),
        now: Some(Arc::new(now)),
    });
    Setup {
        service,
        by_id,
        progress,
        details,
        cache,
        on_saved,
        peak,
    }
}

/// A `thumb` that answers from the URL alone.
fn thumb_by_url(answer: impl Fn(&str) -> Option<String> + Send + Sync + 'static) -> Option<Thumb> {
    Some(Arc::new(move |url, _policy| {
        futures::future::ready(answer(&url)).boxed()
    }))
}

/// `policy?.onNetworkError?.(url)`.
fn network_error(policy: &Option<MediaPolicy>, url: &str) {
    if let Some(told) = policy.as_ref().and_then(|p| p.on_network_error.as_ref()) {
        told(url, None);
    }
}

// steamScreenshotsDue

#[test]
fn is_due_for_a_steam_game_never_read_a_month_old_or_with_a_thumbnail_not_saved() {
    let due = |record| steam_screenshots_due(&steam_game(1, record), now());
    assert!(due(None));
    let done = saved_shot("t", "f", "media://x");
    assert!(!due(record(vec![done.clone()], NOW_ISO)));
    assert!(due(record(vec![shot("t", "f")], NOW_ISO)));
    let missing = SteamScreenshot {
        missing: Some(true),
        ..shot("t", "f")
    };
    assert!(!due(record(vec![missing], NOW_ISO)));
    let old =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(now() - STEAM_SCREENSHOTS_TTL_MS)
            .expect("a date")
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    assert!(due(record(vec![done], &old)));
}

#[test]
fn is_never_due_for_a_game_that_is_not_a_steam_game() {
    let game = Game {
        source: SourceId::Epic,
        ..steam_game(1, None)
    };
    assert!(!steam_screenshots_due(&game, now()));
}

// mergeScreenshotList

#[test]
fn keeps_a_saved_thumbnail_for_the_same_screenshot_whatever_steams_t_says() {
    let merged = merge_screenshot_list(
        &[
            shot("https://cdn/a.jpg?t=2", "https://cdn/A.jpg?t=2"),
            shot("https://cdn/b.jpg", "B"),
        ],
        Some(&[saved_shot("https://cdn/a.jpg?t=1", "x", "media://a")]),
    );
    assert_eq!(
        merged,
        vec![
            saved_shot(
                "https://cdn/a.jpg?t=2",
                "https://cdn/A.jpg?t=2",
                "media://a"
            ),
            shot("https://cdn/b.jpg", "B"),
        ]
    );
}

// createSteamScreenshots

#[tokio::test]
async fn downloads_every_steam_game_list_and_thumbnails_once_reporting_progress_and_ending_at_0() {
    let epic = Game {
        id: "epic:9".to_string(),
        source: SourceId::Epic,
        ..steam_game(9, None)
    };
    let t = setup(
        vec![steam_game(1, None), steam_game(2, None), epic],
        Options::default(),
    );
    t.pass().await;
    assert_eq!(t.details_calls().len(), 2);
    assert_eq!(t.thumb_calls().len(), 4);
    let items = t.items("steam:1");
    assert_eq!(items.len(), 2);
    for item in &items {
        assert_eq!(
            item.local,
            Some(format!(
                "media://cache/steam:1/steam-thumb-{}.jpg",
                screenshot_key(item)
            ))
        );
    }
    // Named by the screenshot, never by its place in the list.
    assert_ne!(screenshot_key(&items[0]), screenshot_key(&items[1]));
    let progress = t.progress.lock().clone();
    assert_eq!((progress[0].done, progress[0].total), (0, 2));
    assert_eq!(progress.last(), Some(&ScreenshotsProgress::default()));
    // Nothing is due any more.
    t.pass().await;
    assert_eq!(t.details_calls().len(), 2);
}

#[tokio::test]
async fn never_runs_two_passes_at_once_a_kick_while_one_runs_makes_it_look_again_afterwards() {
    let t = setup(
        (1..=3).map(|id| steam_game(id, None)).collect(),
        Options::default(),
    );
    t.service.kick();
    t.service.kick();
    t.service.kick();
    t.service.idle().await;
    assert_eq!(t.peak.load(Ordering::SeqCst), 1);
    assert_eq!(t.details_calls().len(), 3);
}

#[tokio::test]
async fn marks_a_thumbnail_the_cdn_does_not_have_and_leaves_one_that_failed_on_the_network_for_next_time(
) {
    let t = setup(
        vec![steam_game(1, None)],
        Options {
            thumb: Some(Arc::new(|url, policy| {
                // ss_0 is a 404: the answer is "no such file".
                if !url.contains("ss_0") {
                    network_error(&policy, &url);
                }
                futures::future::ready(None).boxed()
            })),
            ..Default::default()
        },
    );
    t.pass().await;
    let items = t.items("steam:1");
    assert_eq!(items[0].missing, Some(true));
    assert_eq!(items[1].missing, None);
    assert_eq!(items[1].local, None);
}

#[tokio::test]
async fn stops_the_pass_after_five_games_in_a_row_fail() {
    let t = setup(
        (1..=8).map(|id| steam_game(id, None)).collect(),
        Options {
            details: Some(Arc::new(|_| {
                futures::future::ready(Err(anyhow::anyhow!("Steam is down"))).boxed()
            })),
            ..Default::default()
        },
    );
    t.pass().await;
    assert_eq!(t.details_calls().len(), 5);
}

#[tokio::test]
async fn gives_a_page_the_saved_list_else_reads_it_from_steam_once_even_when_asked_twice() {
    let saved = vec![saved_shot("t", "f", "media://t")];
    let t = setup(
        vec![
            steam_game(5, record(saved.clone(), NOW_ISO)),
            steam_game(6, None),
        ],
        Options::default(),
    );
    assert_eq!(t.service.for_game("steam:5").await, Some(saved));
    let (a, b) = tokio::join!(t.service.for_game("steam:6"), t.service.for_game("steam:6"));
    assert_eq!(a.as_ref().map(Vec::len), Some(2));
    assert_eq!(b, a);
    assert_eq!(t.details_calls().len(), 1);
    assert_eq!(t.service.for_game("nope").await, None);
}

#[tokio::test]
async fn gives_up_a_thumbnail_after_three_failed_passes_and_stops_a_game_at_its_first_network_failure(
) {
    let t = setup(
        vec![steam_game(1, None)],
        Options {
            thumb: Some(Arc::new(|url, policy| {
                network_error(&policy, &url);
                futures::future::ready(None).boxed()
            })),
            ..Default::default()
        },
    );
    for pass in 1..=3 {
        t.pass().await;
        assert_eq!(t.thumb_calls().len(), pass);
    }
    let items = t.items("steam:1");
    assert_eq!(items[0].failures, Some(3));
    assert_eq!(items[0].missing, Some(true));
    assert_eq!(items[1].missing, None);
}

#[tokio::test]
async fn drops_the_thumbnails_of_screenshots_a_refreshed_list_no_longer_has() {
    let t = setup(vec![steam_game(1, None)], Options::default());
    t.pass().await;
    let pruned = t.cache.pruned.lock().clone();
    assert_eq!(pruned.len(), 1);
    assert_eq!(pruned[0].1.len(), 2);
}

#[tokio::test]
async fn removes_the_media_folder_of_a_game_removed_while_its_thumbnails_downloaded() {
    let by_id = games_of(vec![steam_game(1, None)]);
    let games = by_id.clone();
    let t = setup_with(
        by_id,
        Options {
            thumb: thumb_by_url(move |_| {
                games.lock().shift_remove("steam:1");
                Some("media://x".to_string())
            }),
            ..Default::default()
        },
    );
    t.pass().await;
    assert_eq!(*t.cache.removed.lock(), vec!["steam:1".to_string()]);
}

#[tokio::test]
async fn tells_the_open_game_page_what_it_saved() {
    let t = setup(
        vec![steam_game(1, None)],
        Options {
            details: Some(Arc::new(|app_id| {
                futures::future::ready(Ok(Some(page(app_id, 1)))).boxed()
            })),
            thumb: thumb_by_url(|_| Some("media://x".to_string())),
            ..Default::default()
        },
    );
    t.pass().await;
    assert_eq!(*t.on_saved.lock(), vec!["steam:1", "steam:1"]);
}

// Not in the TS tests: what a promise and JavaScript's one thread gave for free.

#[tokio::test]
async fn a_list_asked_for_by_a_page_that_went_away_is_still_read_and_saved() {
    let t = setup(vec![steam_game(1, None)], Options::default());
    {
        let mut asked = Box::pin(t.service.for_game("steam:1"));
        assert!(futures::poll!(asked.as_mut()).is_pending());
    }
    for _ in 0..200 {
        if !t.on_saved.lock().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(*t.on_saved.lock(), vec!["steam:1"]);
    assert_eq!(t.items("steam:1").len(), 2);
    assert_eq!(t.details_calls(), vec![1]);
}

#[tokio::test]
async fn kick_works_from_a_thread_outside_the_runtime() {
    let t = setup(vec![steam_game(1, None)], Options::default());
    std::thread::scope(|scope| {
        scope
            .spawn(|| t.service.kick())
            .join()
            .expect("no panic outside the runtime");
    });
    t.service.idle().await;
    assert_eq!(t.details_calls(), vec![1]);
}

#[test]
fn reads_the_lists_date_as_date_parse_does() {
    let due = |updated_at: &str| {
        let items = vec![saved_shot("t", "f", "media://x")];
        steam_screenshots_due(&steam_game(1, record(items, updated_at)), now())
    };
    assert!(!due("2026-11-10"));
    assert!(due("2026-10-01"));
    assert!(due("not a date"));
}

// the Drive screenshot mirror

fn mirrored_list(app_id: i64, n: usize, mirrored_count: usize) -> Vec<MirroredScreenshot> {
    (0..n)
        .map(|i| MirroredScreenshot {
            thumbnail: thumb_url(app_id, i),
            full: full_url(app_id, i),
            drive: (i < mirrored_count).then(|| format!("drive-{app_id}-{i}")),
        })
        .collect()
}

fn listed(list: Vec<MirroredScreenshot>) -> MirrorEntry {
    MirrorEntry {
        list: Some(list),
        files: HashMap::new(),
    }
}

struct FakeMirror {
    games: HashMap<i64, MirrorEntry>,
    asked: Mutex<Vec<i64>>,
    released: AtomicUsize,
}

fn fake_mirror(games: impl IntoIterator<Item = (i64, MirrorEntry)>) -> Arc<FakeMirror> {
    Arc::new(FakeMirror {
        games: games.into_iter().collect(),
        asked: Mutex::default(),
        released: AtomicUsize::new(0),
    })
}

#[async_trait]
impl ScreenshotMirror for FakeMirror {
    async fn for_app(&self, app_id: i64) -> anyhow::Result<Option<MirrorEntry>> {
        self.asked.lock().push(app_id);
        Ok(self.games.get(&app_id).cloned())
    }

    fn file_url(&self, drive_id: &str) -> String {
        format!("https://drive/{drive_id}")
    }

    fn release(&self) {
        self.released.fetch_add(1, Ordering::SeqCst);
    }
}

fn with_mirror(mirror: Arc<FakeMirror>) -> Options {
    Options {
        mirror: Some(mirror),
        ..Default::default()
    }
}

#[tokio::test]
async fn takes_a_never_read_games_list_and_thumbnails_from_the_mirror_with_no_steam_read() {
    let mirror = fake_mirror([(10, listed(mirrored_list(10, 3, 3)))]);
    let t = setup(vec![steam_game(10, None)], with_mirror(mirror));
    t.pass().await;
    assert_eq!(t.details_calls(), Vec::<i64>::new());
    let mut urls = t.urls();
    urls.sort();
    assert_eq!(
        urls,
        vec![
            "https://drive/drive-10-0",
            "https://drive/drive-10-1",
            "https://drive/drive-10-2"
        ]
    );
    // A Drive answer must be an image (its error pages are HTML).
    assert!(t.thumb_calls().iter().all(|c| c.image_only));
    let items = t.items("steam:10");
    let fulls: Vec<String> = items.iter().map(|s| s.full.clone()).collect();
    assert_eq!(fulls, (0..3).map(|i| full_url(10, i)).collect::<Vec<_>>());
    assert!(items.iter().all(|s| s.local.is_some()));
    // The Drive file never reaches the library file.
    let written = serde_json::to_value(&items).expect("json");
    assert!(written
        .as_array()
        .expect("a list")
        .iter()
        .all(|s| s.get("drive").is_none()));
}

#[tokio::test]
async fn falls_back_to_steam_for_a_thumbnail_the_mirror_lacks_or_fails_to_give() {
    let mirror = fake_mirror([(11, listed(mirrored_list(11, 3, 2)))]);
    let t = setup(
        vec![steam_game(11, None)],
        Options {
            thumb: thumb_by_url(|url| {
                (url != "https://drive/drive-11-0").then(|| format!("media://{url}"))
            }),
            ..with_mirror(mirror)
        },
    );
    t.pass().await;
    let urls = t.urls();
    assert!(urls.contains(&thumb_url(11, 0)));
    assert!(urls.contains(&thumb_url(11, 2)));
    assert!(!urls.contains(&thumb_url(11, 1)));
    assert!(t.items("steam:11").iter().all(|s| s.local.is_some()));
}

/// `vi.advanceTimersByTime(ms)`, and the tasks its timers wake.
async fn advance(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn lets_the_mirrors_manifest_go_a_while_after_the_last_pass_that_used_it() {
    let mirror = fake_mirror([
        (50, listed(mirrored_list(50, 1, 1))),
        (51, listed(mirrored_list(51, 1, 1))),
    ]);
    let released = || mirror.released.load(Ordering::SeqCst);
    let t = setup(vec![steam_game(50, None)], with_mirror(mirror.clone()));
    t.pass().await;
    assert_eq!(released(), 0);
    // Another first-time pass inside the wait keeps the manifest and starts the wait again.
    advance(MIRROR_RELEASE_AFTER_MS - 1000).await;
    t.by_id
        .lock()
        .insert("steam:51".to_string(), steam_game(51, None));
    t.pass().await;
    advance(MIRROR_RELEASE_AFTER_MS - 1000).await;
    assert_eq!(released(), 0);
    advance(1000).await;
    assert_eq!(released(), 1);
    t.service.dispose();
    assert!(!t.service.release_pending());
}

#[tokio::test]
async fn reads_a_game_the_mirror_does_not_have_from_steam() {
    let t = setup(vec![steam_game(12, None)], with_mirror(fake_mirror([])));
    t.pass().await;
    assert_eq!(t.details_calls(), vec![12]);
    assert_eq!(t.urls(), vec![thumb_url(12, 0), thumb_url(12, 1)]);
}

#[tokio::test]
async fn is_left_alone_when_every_game_has_been_read_before_not_a_first_time_setup() {
    let game = steam_game(13, record(vec![shot("https://cdn/13/a.jpg", "f")], NOW_ISO));
    let mirror = fake_mirror([(13, listed(mirrored_list(13, 1, 1)))]);
    let t = setup(vec![game], with_mirror(mirror.clone()));
    t.pass().await;
    assert_eq!(*mirror.asked.lock(), Vec::<i64>::new());
    assert_eq!(t.urls(), vec!["https://cdn/13/a.jpg"]);
}

#[tokio::test]
async fn stops_using_a_failing_mirror_for_the_rest_of_the_pass() {
    let ids = [20, 21, 22];
    let mirror = fake_mirror(ids.map(|id| (id, listed(mirrored_list(id, 6, 6)))));
    let t = setup(
        ids.iter().map(|id| steam_game(*id, None)).collect(),
        Options {
            thumb: thumb_by_url(|url| {
                (!url.starts_with("https://drive/")).then(|| format!("media://{url}"))
            }),
            ..with_mirror(mirror)
        },
    );
    t.pass().await;
    let drive_calls = t
        .urls()
        .iter()
        .filter(|url| url.starts_with("https://drive/"))
        .count();
    assert!(drive_calls < 18, "{drive_calls} calls");
    for id in ids {
        assert!(t
            .items(&format!("steam:{id}"))
            .iter()
            .all(|s| s.local.is_some()));
    }
}

#[tokio::test]
async fn takes_a_game_the_manifest_lacks_from_its_folders_files_its_list_from_steam() {
    let key0 = screenshot_key(&shot(&thumb_url(30, 0), ""));
    let mirror = fake_mirror([(
        30,
        MirrorEntry {
            list: None,
            files: HashMap::from([(key0, "file-0".to_string())]),
        },
    )]);
    let t = setup(vec![steam_game(30, None)], with_mirror(mirror));
    t.pass().await;
    assert_eq!(t.details_calls(), vec![30]);
    assert_eq!(
        t.urls(),
        vec!["https://drive/file-0".to_string(), thumb_url(30, 1)]
    );
}

#[tokio::test]
async fn keeps_steams_cdn_to_one_download_at_a_time_while_the_mirror_runs_several() {
    /// Downloads running now, and the most at once.
    #[derive(Default)]
    struct Load {
        now: AtomicUsize,
        peak: AtomicUsize,
    }
    let drive = Arc::new(Load::default());
    let cdn = Arc::new(Load::default());
    let thumb: Thumb = Arc::new({
        let (drive, cdn) = (drive.clone(), cdn.clone());
        move |url, _policy| {
            let load = if url.starts_with("https://drive/") {
                drive.clone()
            } else {
                cdn.clone()
            };
            async move {
                let running = load.now.fetch_add(1, Ordering::SeqCst) + 1;
                load.peak.fetch_max(running, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(2)).await;
                load.now.fetch_sub(1, Ordering::SeqCst);
                Some(format!("media://{url}"))
            }
            .boxed()
        }
    });
    let t = setup(
        vec![steam_game(40, None)],
        Options {
            thumb: Some(thumb),
            ..with_mirror(fake_mirror([(40, listed(mirrored_list(40, 12, 6)))]))
        },
    );
    t.pass().await;
    assert!(drive.peak.load(Ordering::SeqCst) > 1);
    assert_eq!(cdn.peak.load(Ordering::SeqCst), 1);
    assert_eq!(t.thumb_calls().len(), 12);
}
