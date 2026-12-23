// Port of src/main/scrapers/thegamesdb.test.ts.
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, MetadataCandidate, ScraperId, Settings, SourceId};
use serde_json::{json, Value};
use url::Url;

use super::http::{set_fetch_for_tests, FetchRequest, HttpError, RateLimiter};
use super::test_helpers::json_response;
use super::thegamesdb::{create_the_games_db_scraper, TheGamesDbOptions, TheGamesDbScraper};
use super::types::{ScrapedMedia, Scraper};
use crate::logger::Logger;

const CDN: &str = "https://cdn.thegamesdb.net/images/";

fn base_urls() -> Value {
    json!({
        "original": format!("{CDN}original/"),
        "small": format!("{CDN}small/"),
        "thumb": format!("{CDN}thumb/"),
        "cropped_center_thumb": format!("{CDN}cropped_center_thumb/"),
        "medium": format!("{CDN}medium/"),
        "large": format!("{CDN}large/")
    })
}

/// Spec example from docs/research/metadata-apis.md section 4.3.
fn sonic() -> Value {
    json!({
        "id": 53,
        "game_title": "Sonic the Hedgehog",
        "release_date": "1991-06-23",
        "platform": 18,
        "players": 1,
        "overview": "Join Sonic in his quest to stop Dr. Robotnik.",
        "last_updated": "2022-03-15 10:22:45",
        "rating": "E - Everyone",
        "coop": "No",
        "youtube": "E8VPmADC4aA",
        "developers": [1296],
        "genres": [1],
        "publishers": [1]
    })
}

fn games_response(game: Value, v11: bool) -> Value {
    let platforms = json!({ "18": { "id": 18, "name": "Sega Genesis", "alias": "sega-genesis" } });
    json!({
        "code": 200,
        "status": "Success",
        "remaining_monthly_allowance": 249,
        "extra_allowance": 0,
        "allowance_refresh_timer": 2592000,
        "data": { "count": 1, "games": [game] },
        "include": {
            "boxart": {
                "base_url": base_urls(),
                "data": {
                    "53": [{
                        "id": 17438,
                        "type": "boxart",
                        "side": "front",
                        "filename": "boxart/front/53-1.jpg",
                        "resolution": "1521x2156"
                    }]
                }
            },
            "platform": if v11 { json!({ "data": platforms }) } else { platforms }
        },
        "pages": { "previous": null, "current": "x", "next": null }
    })
}

fn images() -> Value {
    json!({
        "code": 200,
        "status": "Success",
        "remaining_monthly_allowance": 248,
        "data": {
            "count": 6,
            "base_url": base_urls(),
            "images": {
                "53": [
                    {
                        "id": 17438,
                        "type": "boxart",
                        "side": "front",
                        "filename": "boxart/front/53-1.jpg",
                        "resolution": "1521x2156"
                    },
                    { "id": 2, "type": "boxart", "side": "back", "filename": "boxart/back/53-1.jpg" },
                    { "id": 3, "type": "fanart", "filename": "fanart/53-1.jpg" },
                    { "id": 4, "type": "clearlogo", "filename": "clearlogo/53-1.png" },
                    { "id": 5, "type": "screenshot", "filename": "screenshots/53-1.jpg" },
                    { "id": 6, "type": "titlescreen", "filename": "titlescreen/53-1.jpg" }
                ]
            }
        }
    })
}

fn genres() -> Value {
    json!({ "code": 200, "data": { "count": 1, "genres": { "1": { "id": 1, "name": "Action" } } } })
}

fn developers() -> Value {
    json!({
        "code": 200,
        "data": { "count": 1, "developers": { "1296": { "id": 1296, "name": "Sonic Team" } } }
    })
}

fn publishers() -> Value {
    json!({ "code": 200, "data": { "count": 1, "publishers": { "1": { "id": 1, "name": "SEGA" } } } })
}

struct Api {
    calls: Arc<Mutex<Vec<Url>>>,
}

impl Api {
    fn calls(&self) -> Vec<Url> {
        self.calls.lock().clone()
    }

    fn count(&self, path: &str) -> usize {
        self.calls().iter().filter(|url| url.path() == path).count()
    }
}

/// `afterEach(() => vi.unstubAllGlobals())`
impl Drop for Api {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

fn param(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn stub_api(routes: Vec<(&'static str, u16, Value)>) -> Api {
    let calls: Arc<Mutex<Vec<Url>>> = Arc::default();
    let recorded = Arc::clone(&calls);
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let url = Url::parse(&request.url).expect("a request URL");
        recorded.lock().push(url.clone());
        let response = match routes.iter().find(|(path, _, _)| *path == url.path()) {
            Some((_, status, body)) => json_response(body, *status),
            None => json_response(&json!({ "code": 404, "status": "Not Found" }), 404),
        };
        async move { Ok(response) }.boxed()
    })));
    Api { calls }
}

fn settings_with(api_key: &str) -> Settings {
    let mut settings = default_settings();
    settings.scrapers.thegamesdb.api_key = api_key.to_string();
    settings
}

fn settings() -> Settings {
    settings_with("tgdbkey")
}

fn game() -> Game {
    serde_json::from_value(json!({
        "id": "rom:genesis:abc",
        "source": "rom",
        "externalId": "Sonic the Hedgehog (USA, Europe).md",
        "platformId": "genesis",
        "title": "Sonic the Hedgehog (USA, Europe)",
        "sortTitle": "sonic the hedgehog",
        "installed": true,
        "romPath": "D:\\roms\\genesis\\Sonic the Hedgehog (USA, Europe).md",
        "launch": {
            "kind": "emulator",
            "systemId": "genesis",
            "romPath": "D:\\roms\\genesis\\Sonic the Hedgehog (USA, Europe).md"
        },
        "tracking": { "mode": "spawned" },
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
    .expect("a game")
}

fn candidate(external_id: &str, title: &str) -> MetadataCandidate {
    MetadataCandidate {
        scraper: ScraperId::Thegamesdb,
        external_id: external_id.to_string(),
        title: title.to_string(),
        by_id: None,
        alt_titles: None,
        release_date: None,
        platform: None,
        platform_ids: None,
        cover: None,
    }
}

fn new_scraper() -> TheGamesDbScraper {
    create_the_games_db_scraper(TheGamesDbOptions {
        limiter: Some(Arc::new(RateLimiter::new(10_000.0, 100.0))),
        log: Some(Logger::silent()),
        ..TheGamesDbOptions::default()
    })
}

#[test]
fn is_configured_only_with_an_api_key() {
    let scraper = new_scraper();
    assert_eq!(scraper.id(), ScraperId::Thegamesdb);
    assert!(!scraper.is_configured(&settings_with("")));
    assert!(scraper.is_configured(&settings()));
}

#[tokio::test]
async fn searches_by_cleaned_name_with_the_platform_filter_and_maps_candidates_with_boxart_thumbnails(
) {
    let api = stub_api(vec![(
        "/v1.1/Games/ByGameName",
        200,
        games_response(sonic(), true),
    )]);
    let candidates = new_scraper()
        .search(&game(), &settings(), None)
        .await
        .unwrap();
    let calls = api.calls();
    assert_eq!(calls.len(), 1);
    let url = &calls[0];
    assert_eq!(
        format!("{}{}", url.origin().ascii_serialization(), url.path()),
        "https://api.thegamesdb.net/v1.1/Games/ByGameName"
    );
    assert_eq!(param(url, "apikey"), some("tgdbkey"));
    assert_eq!(param(url, "name"), some("Sonic the Hedgehog"));
    assert_eq!(param(url, "filter[platform]"), some("18"));
    assert_eq!(param(url, "include"), some("boxart,platform"));
    assert!(param(url, "fields").unwrap().contains("overview"));
    assert_eq!(
        candidates,
        [MetadataCandidate {
            release_date: some("1991-06-23"),
            platform: some("Sega Genesis"),
            platform_ids: Some(vec![18]),
            cover: Some(format!("{CDN}small/boxart/front/53-1.jpg")),
            ..candidate("53", "Sonic the Hedgehog")
        }]
    );
}

#[tokio::test]
async fn uses_the_pc_platform_for_store_games_no_filter_for_unknown_systems_and_reads_the_v1_platform_shape(
) {
    let api = stub_api(vec![(
        "/v1.1/Games/ByGameName",
        200,
        games_response(sonic(), false),
    )]);
    let scraper = new_scraper();
    let store_game = Game {
        id: "steam:620".to_string(),
        source: SourceId::Steam,
        external_id: "620".to_string(),
        platform_id: "steam".to_string(),
        title: "Portal 2".to_string(),
        ..game()
    };
    let candidates = scraper
        .search(&store_game, &settings(), None)
        .await
        .unwrap();
    let unknown = Game {
        platform_id: "unknownsys".to_string(),
        ..game()
    };
    scraper
        .search(&unknown, &settings(), Some("Sonic"))
        .await
        .unwrap();
    let calls = api.calls();
    assert_eq!(param(&calls[0], "filter[platform]"), some("1"));
    assert_eq!(param(&calls[0], "name"), some("Portal 2"));
    assert_eq!(param(&calls[1], "filter[platform]"), None);
    assert_eq!(param(&calls[1], "name"), some("Sonic"));
    assert_eq!(candidates[0].platform, some("Sega Genesis"));
}

#[tokio::test]
async fn fetches_images_and_resolves_genre_developer_and_publisher_ids_from_the_cached_tables() {
    let api = stub_api(vec![
        ("/v1.1/Games/ByGameName", 200, games_response(sonic(), true)),
        ("/v1/Games/Images", 200, images()),
        ("/v1/Genres", 200, genres()),
        ("/v1/Developers", 200, developers()),
        ("/v1/Publishers", 200, publishers()),
    ]);
    let scraper = new_scraper();
    let candidates = scraper.search(&game(), &settings(), None).await.unwrap();
    let result = scraper
        .fetch(&game(), &candidates[0], &settings(), None)
        .await
        .unwrap();
    assert_eq!(api.count("/v1/Games/ByGameID"), 0);
    assert_eq!(api.count("/v1/Games/Images"), 1);
    let calls = api.calls();
    let images_call = calls
        .iter()
        .find(|url| url.path() == "/v1/Games/Images")
        .unwrap();
    assert_eq!(param(images_call, "games_id"), some("53"));
    assert_eq!(
        param(images_call, "filter[type]"),
        some("boxart,fanart,clearlogo,screenshot,titlescreen")
    );
    assert_eq!(result.title.as_deref(), Some("Sonic the Hedgehog"));
    assert_eq!(
        serde_json::to_value(&result.metadata).unwrap(),
        json!({
            "sources": { "thegamesdb": "53" },
            "description": "Join Sonic in his quest to stop Dr. Robotnik.",
            "releaseDate": "1991-06-23",
            "developers": ["Sonic Team"],
            "publishers": ["SEGA"],
            "genres": ["Action"],
            "players": "1",
            "tags": ["E - Everyone"]
        })
    );
    assert_eq!(
        result.media,
        ScrapedMedia {
            cover: Some(format!("{CDN}large/boxart/front/53-1.jpg")),
            hero: Some(format!("{CDN}large/fanart/53-1.jpg")),
            logo: Some(format!("{CDN}large/clearlogo/53-1.png")),
            screenshots: Some(vec![
                format!("{CDN}large/screenshots/53-1.jpg"),
                format!("{CDN}large/titlescreen/53-1.jpg")
            ]),
            ..ScrapedMedia::default()
        }
    );

    // A second fetch reuses the tables (one call each) and only asks for the images again.
    scraper
        .fetch(&game(), &candidates[0], &settings(), None)
        .await
        .unwrap();
    assert_eq!(api.count("/v1/Genres"), 1);
    assert_eq!(api.count("/v1/Developers"), 1);
    assert_eq!(api.count("/v1/Publishers"), 1);
    assert_eq!(api.count("/v1/Games/Images"), 2);
}

#[tokio::test]
async fn fetches_an_uncached_id_with_by_game_id_and_survives_a_failing_lookup_table_or_image_list()
{
    let mut coop = sonic();
    coop["coop"] = json!("Yes");
    coop["players"] = json!(2);
    let api = stub_api(vec![
        ("/v1/Games/ByGameID", 200, games_response(coop, true)),
        ("/v1/Genres", 200, genres()),
        (
            "/v1/Developers",
            403,
            json!({ "code": 403, "status": "Forbidden" }),
        ),
        ("/v1/Publishers", 200, publishers()),
    ]);
    let result = new_scraper()
        .fetch(&game(), &candidate("53", "Sonic"), &settings(), None)
        .await
        .unwrap();
    let calls = api.calls();
    assert_eq!(calls[0].path(), "/v1/Games/ByGameID");
    assert_eq!(param(&calls[0], "id"), some("53"));
    assert_eq!(result.metadata.developers, None);
    assert_eq!(result.metadata.publishers, Some(vec!["SEGA".to_string()]));
    assert_eq!(result.metadata.genres, Some(vec!["Action".to_string()]));
    assert_eq!(result.metadata.players, some("2"));
    assert_eq!(
        result.metadata.tags,
        Some(vec!["E - Everyone".to_string(), "Co-op".to_string()])
    );
    // Images answered 404: the boxart from the game record is still used.
    assert_eq!(
        result.media,
        ScrapedMedia {
            cover: Some(format!("{CDN}large/boxart/front/53-1.jpg")),
            ..ScrapedMedia::default()
        }
    );
}

#[tokio::test]
async fn reports_a_rejected_key_with_a_message_the_ui_can_show() {
    let _api = stub_api(vec![(
        "/v1.1/Games/ByGameName",
        418,
        json!({ "code": 418, "status": "Unknown Error Code" }),
    )]);
    let err = new_scraper()
        .search(&game(), &settings(), None)
        .await
        .unwrap_err();
    let http = err.downcast_ref::<HttpError>().expect("an HttpError");
    assert_eq!(
        http.message,
        "TheGamesDB: invalid API key or monthly allowance exhausted"
    );
    assert!(http.url.contains("apikey=***"));
    assert!(!http.url.contains("tgdbkey"));
}

#[tokio::test]
async fn refuses_to_run_without_a_key_and_rejects_malformed_ids() {
    let api = stub_api(vec![]);
    let err = new_scraper()
        .search(&game(), &settings_with(""), None)
        .await
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("TheGamesDB: API key not configured"));
    let err = new_scraper()
        .fetch(&game(), &candidate("53;x", "x"), &settings(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid game id"));
    assert!(api.calls().is_empty());
}
