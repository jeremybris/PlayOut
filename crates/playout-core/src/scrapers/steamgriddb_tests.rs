// Port of src/main/scrapers/steamgriddb.test.ts.
use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{ArtKind, Game, MetadataCandidate, ScraperId, Settings, SourceId};
use serde_json::{json, Value};
use url::Url;

use super::http::{set_fetch_for_tests, FetchRequest, HttpError, RateLimiter};
use super::steamgriddb::{
    create_steam_grid_db_scraper, pick_image, ImageKind, SgdbImage, SteamGridDbOptions,
    SteamGridDbScraper,
};
use super::test_helpers::json_response;
use super::types::{ScrapedMedia, Scraper};
use crate::logger::Logger;

const BASE: &str = "https://www.steamgriddb.com/api/v2";

// Spec examples from docs/research/metadata-apis.md section 1.3.
fn game_hl2() -> Value {
    json!({
        "success": true,
        "data": {
            "id": 2254,
            "name": "Half-Life 2",
            "types": ["steam"],
            "verified": true,
            "release_date": 1101772800
        }
    })
}

fn search_portal() -> Value {
    json!({
        "success": true,
        "data": [
            { "id": 5250, "name": "Portal 2", "types": ["steam"], "verified": true, "release_date": 1303171200 },
            { "id": 5251, "name": "Portal 2 - Sixense MotionPack", "types": ["steam"], "verified": true }
        ]
    })
}

fn grids() -> Value {
    json!({
        "success": true,
        "page": 0,
        "total": 2,
        "limit": 50,
        "data": [
            {
                "id": 1,
                "score": 9,
                "style": "alternate",
                "url": "https://cdn2.steamgriddb.com/grid/wide.png",
                "thumb": "https://cdn2.steamgriddb.com/thumb/wide.jpg",
                "tags": [],
                "author": { "name": "a" },
                "width": 460,
                "height": 215,
                "mime": "image/png"
            },
            {
                "id": 2,
                "score": 3,
                "style": "alternate",
                "url": "https://cdn2.steamgriddb.com/grid/tall.jpg",
                "thumb": "https://cdn2.steamgriddb.com/thumb/tall.jpg",
                "tags": [],
                "author": { "name": "b" },
                "width": 600,
                "height": 900,
                "mime": "image/jpeg"
            }
        ]
    })
}

fn heroes() -> Value {
    json!({
        "success": true,
        "data": [
            {
                "id": 3,
                "score": 5,
                "url": "https://cdn2.steamgriddb.com/hero/big.png",
                "width": 3840,
                "height": 1240,
                "mime": "image/png"
            },
            {
                "id": 4,
                "score": 4,
                "url": "https://cdn2.steamgriddb.com/hero/std.png",
                "width": 1920,
                "height": 620,
                "mime": "image/png"
            }
        ]
    })
}

fn logos() -> Value {
    json!({
        "success": true,
        "data": [
            {
                "id": 5,
                "score": 7,
                "style": "official",
                "url": "https://cdn2.steamgriddb.com/logo/a.webp",
                "mime": "image/webp"
            },
            {
                "id": 6,
                "score": 6,
                "style": "official",
                "url": "https://cdn2.steamgriddb.com/logo/b.png",
                "mime": "image/png"
            }
        ]
    })
}

fn icons() -> Value {
    json!({
        "success": true,
        "data": [
            {
                "id": 7,
                "score": 9,
                "url": "https://cdn2.steamgriddb.com/icon/a.ico",
                "width": 256,
                "height": 256,
                "mime": "image/vnd.microsoft.icon"
            },
            {
                "id": 8,
                "score": 8,
                "url": "https://cdn2.steamgriddb.com/icon/small.png",
                "width": 32,
                "height": 32,
                "mime": "image/png"
            },
            {
                "id": 9,
                "score": 2,
                "url": "https://cdn2.steamgriddb.com/icon/b.png",
                "width": 256,
                "height": 256,
                "mime": "image/png"
            }
        ]
    })
}

#[derive(Clone)]
struct Call {
    url: Url,
    authorization: Option<String>,
}

impl Call {
    fn param(&self, name: &str) -> Option<String> {
        self.url
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

struct Api {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Api {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| c.url.path().to_string())
            .collect()
    }
}

/// `afterEach(() => vi.unstubAllGlobals())`
impl Drop for Api {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// Stub fetch with a path -> (status, body) map; unknown paths answer 404 like the real API.
fn stub_api_with(routes: Vec<(&'static str, u16, Value)>) -> Api {
    let calls: Arc<Mutex<Vec<Call>>> = Arc::default();
    let recorded = Arc::clone(&calls);
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let url = Url::parse(&request.url).expect("a request URL");
        recorded.lock().push(Call {
            url: url.clone(),
            authorization: request.header("authorization").map(str::to_string),
        });
        let path = url.path().replacen("/api/v2", "", 1);
        let response = match routes.iter().find(|(route, _, _)| *route == path) {
            Some((_, status, body)) => json_response(body, *status),
            None => json_response(
                &json!({ "success": false, "errors": ["Game not found"] }),
                404,
            ),
        };
        async move { Ok(response) }.boxed()
    })));
    Api { calls }
}

fn stub_api(routes: Vec<(&'static str, Value)>) -> Api {
    stub_api_with(
        routes
            .into_iter()
            .map(|(path, body)| (path, 200, body))
            .collect(),
    )
}

fn settings_with(api_key: &str) -> Settings {
    let mut settings = default_settings();
    settings.scrapers.steamgriddb.api_key = api_key.to_string();
    settings
}

fn settings() -> Settings {
    settings_with("key123")
}

fn game() -> Game {
    serde_json::from_value(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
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
    .expect("a game")
}

fn with_app_id(app_id: i64) -> Game {
    Game {
        extra: Some(
            [("steamAppId".to_string(), json!(app_id))]
                .into_iter()
                .collect(),
        ),
        ..game()
    }
}

fn ssx_rom() -> Game {
    Game {
        id: "rom:xbox360:x".to_string(),
        source: SourceId::Rom,
        external_id: "SSX (USA).iso".to_string(),
        platform_id: "xbox360".to_string(),
        title: "SSX".to_string(),
        extra: None,
        ..game()
    }
}

fn candidate(external_id: &str, title: &str, release_date: Option<&str>) -> MetadataCandidate {
    MetadataCandidate {
        scraper: ScraperId::Steamgriddb,
        external_id: external_id.to_string(),
        title: title.to_string(),
        by_id: None,
        alt_titles: None,
        release_date: release_date.map(str::to_string),
        platform: None,
        platform_ids: None,
        cover: None,
    }
}

fn scraper() -> SteamGridDbScraper {
    create_steam_grid_db_scraper(SteamGridDbOptions {
        limiter: Some(Arc::new(RateLimiter::new(10_000.0, 100.0))),
        log: Some(Logger::silent()),
        ..SteamGridDbOptions::default()
    })
}

fn all_images() -> Api {
    stub_api(vec![
        ("/grids/game/5250", grids()),
        ("/heroes/game/5250", heroes()),
        ("/logos/game/5250", logos()),
        ("/icons/game/5250", icons()),
    ])
}

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

// --- steamGridDbScraper ---

#[test]
fn is_configured_only_with_an_api_key() {
    let scraper = scraper();
    assert_eq!(scraper.id(), ScraperId::Steamgriddb);
    assert!(!scraper.is_configured(&settings_with("")));
    assert!(!scraper.is_configured(&settings_with("  ")));
    assert!(scraper.is_configured(&settings_with("abc")));
}

#[tokio::test]
async fn resolves_steam_games_directly_by_app_id_with_a_bearer_header() {
    let api = stub_api(vec![("/games/steam/620", game_hl2())]);
    let game = Game {
        title: "Half-Life 2".to_string(),
        ..with_app_id(620)
    };
    let candidates = scraper().search(&game, &settings(), None).await.unwrap();
    assert_eq!(
        candidates,
        [MetadataCandidate {
            by_id: Some(true),
            ..candidate("2254", "Half-Life 2", Some("2004-11-30"))
        }]
    );
    let calls = api.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].url.as_str(), format!("{BASE}/games/steam/620"));
    assert_eq!(calls[0].authorization, some("Bearer key123"));
}

#[tokio::test]
async fn names_its_game_for_a_steam_app_id_null_when_it_has_none_undefined_without_an_app_id() {
    let scraper = scraper();
    let api = stub_api(vec![("/games/steam/620", game_hl2())]);
    assert_eq!(
        scraper
            .id_match_of(&with_app_id(620), &settings())
            .await
            .unwrap(),
        Some(some("2254"))
    );
    drop(api);
    let _api = stub_api(vec![]);
    assert_eq!(
        scraper
            .id_match_of(&with_app_id(2523740), &settings())
            .await
            .unwrap(),
        Some(None)
    );
    let epic = Game {
        source: SourceId::Epic,
        external_id: "x".to_string(),
        extra: None,
        ..game()
    };
    assert_eq!(scraper.id_match_of(&epic, &settings()).await.unwrap(), None);
}

#[tokio::test]
async fn falls_back_to_the_steam_external_id_and_then_to_a_name_search_when_the_app_id_is_unknown()
{
    let api = stub_api(vec![("/search/autocomplete/Portal%202", search_portal())]);
    let candidates = scraper().search(&game(), &settings(), None).await.unwrap();
    assert_eq!(
        api.paths(),
        [
            "/api/v2/games/steam/620",
            "/api/v2/search/autocomplete/Portal%202"
        ]
    );
    let ids: Vec<&str> = candidates.iter().map(|c| c.external_id.as_str()).collect();
    assert_eq!(ids, ["5250", "5251"]);
    assert_eq!(
        candidates[0],
        candidate("5250", "Portal 2", Some("2011-04-19"))
    );
    assert_eq!(candidates[1].release_date, None);
}

#[tokio::test]
async fn looks_up_the_release_year_of_games_of_the_same_name_the_search_gives_none_for() {
    let api = stub_api(vec![
        (
            "/search/autocomplete/SSX",
            json!({
                "success": true,
                "data": [
                    { "id": 38268, "name": "SSX", "types": [], "verified": true },
                    { "id": 5404410, "name": "SSX", "types": [], "verified": true },
                    { "id": 999, "name": "SSX Tricky", "types": [], "verified": true }
                ]
            }),
        ),
        (
            "/games/id/38268",
            json!({ "success": true, "data": { "id": 38268, "name": "SSX", "release_date": 972518400 } }),
        ),
        (
            "/games/id/5404410",
            json!({ "success": true, "data": { "id": 5404410, "name": "SSX", "release_date": 1330387200 } }),
        ),
    ]);
    let candidates = scraper()
        .search(&ssx_rom(), &settings(), None)
        .await
        .unwrap();
    let found: Vec<(&str, Option<&str>)> = candidates
        .iter()
        .map(|c| (c.external_id.as_str(), c.release_date.as_deref()))
        .collect();
    assert_eq!(
        found,
        [
            ("38268", Some("2000-10-26")),
            ("5404410", Some("2012-02-28")),
            ("999", None)
        ]
    );
    // Only the two of the same name were looked up (SSX Tricky's year does not matter).
    let mut looked_up = api.paths();
    looked_up.retain(|path| path.contains("/games/id/"));
    assert_eq!(
        looked_up,
        ["/api/v2/games/id/38268", "/api/v2/games/id/5404410"]
    );
}

#[tokio::test]
async fn takes_names_that_differ_only_by_a_mark_or_punctuation_as_the_same_name_for_the_year_look_up(
) {
    let api = stub_api(vec![
        (
            "/search/autocomplete/SSX",
            json!({
                "success": true,
                "data": [
                    { "id": 48268, "name": "SSX", "types": [], "verified": true },
                    { "id": 6404410, "name": "SSX®", "types": [], "verified": true }
                ]
            }),
        ),
        (
            "/games/id/48268",
            json!({ "success": true, "data": { "id": 48268, "name": "SSX", "release_date": 972518400 } }),
        ),
        (
            "/games/id/6404410",
            json!({ "success": true, "data": { "id": 6404410, "name": "SSX®", "release_date": 1330387200 } }),
        ),
    ]);
    let candidates = scraper()
        .search(&ssx_rom(), &settings(), None)
        .await
        .unwrap();
    let dates: Vec<Option<&str>> = candidates
        .iter()
        .map(|c| c.release_date.as_deref())
        .collect();
    assert_eq!(dates, [Some("2000-10-26"), Some("2012-02-28")]);
    let looked_up = api
        .paths()
        .iter()
        .filter(|path| path.contains("/games/id/"))
        .count();
    assert_eq!(looked_up, 2);
}

#[tokio::test]
async fn searches_roms_by_their_cleaned_title_and_lets_an_explicit_query_bypass_the_steam_shortcut()
{
    let api = stub_api(vec![
        (
            "/search/autocomplete/Super%20Mario%20World",
            search_portal(),
        ),
        ("/search/autocomplete/zelda", search_portal()),
    ]);
    let scraper = scraper();
    let rom = Game {
        id: "rom:snes:x".to_string(),
        source: SourceId::Rom,
        external_id: "Super Mario World (USA) [!].sfc".to_string(),
        platform_id: "snes".to_string(),
        title: "Super Mario World (USA) [!]".to_string(),
        ..game()
    };
    scraper.search(&rom, &settings(), None).await.unwrap();
    scraper
        .search(&with_app_id(620), &settings(), Some("zelda"))
        .await
        .unwrap();
    assert_eq!(
        api.paths(),
        [
            "/api/v2/search/autocomplete/Super%20Mario%20World",
            "/api/v2/search/autocomplete/zelda"
        ]
    );
}

#[tokio::test]
async fn fetches_grids_heroes_logos_and_icons_with_the_documented_filters_and_picks_the_best_of_each(
) {
    let api = all_images();
    let result = scraper()
        .fetch(
            &game(),
            &candidate("5250", "Portal 2", Some("2011-04-19")),
            &settings(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        result.media,
        ScrapedMedia {
            cover: some("https://cdn2.steamgriddb.com/grid/tall.jpg"),
            hero: some("https://cdn2.steamgriddb.com/hero/std.png"),
            logo: some("https://cdn2.steamgriddb.com/logo/b.png"),
            icon: some("https://cdn2.steamgriddb.com/icon/b.png"),
            ..ScrapedMedia::default()
        }
    );
    assert_eq!(result.title.as_deref(), Some("Portal 2"));
    assert_eq!(
        serde_json::to_value(&result.metadata).unwrap(),
        json!({ "sources": { "steamgriddb": "5250" }, "releaseDate": "2011-04-19" })
    );
    let calls = api.calls();
    assert_eq!(calls.len(), 4);
    let of = |part: &str| {
        calls
            .iter()
            .find(|c| c.url.path().contains(part))
            .expect("a request")
    };
    let grids = of("/grids/");
    assert_eq!(grids.param("dimensions"), some("600x900,342x482,660x930"));
    assert_eq!(
        grids.param("mimes"),
        some("image/png,image/jpeg,image/webp")
    );
    assert_eq!(grids.param("types"), some("static"));
    assert_eq!(grids.param("nsfw"), some("false"));
    assert_eq!(grids.param("humor"), some("false"));
    assert_eq!(grids.param("epilepsy"), some("false"));
    assert_eq!(
        of("/heroes/").param("dimensions"),
        some("1920x620,3840x1240,1600x650")
    );
    assert_eq!(
        of("/icons/").param("mimes"),
        some("image/png,image/vnd.microsoft.icon")
    );
    for call in &calls {
        assert_eq!(call.authorization, some("Bearer key123"));
    }
}

#[tokio::test]
async fn requests_only_the_kinds_the_caller_still_needs() {
    let api = all_images();
    let result = scraper()
        .fetch(
            &game(),
            &candidate("5250", "Portal 2", None),
            &settings(),
            Some(&[ArtKind::Icon, ArtKind::Hero]),
        )
        .await
        .unwrap();
    assert_eq!(
        result.media,
        ScrapedMedia {
            hero: some("https://cdn2.steamgriddb.com/hero/std.png"),
            icon: some("https://cdn2.steamgriddb.com/icon/b.png"),
            ..ScrapedMedia::default()
        }
    );
    let mut kinds: Vec<String> = api
        .paths()
        .iter()
        .map(|path| path.split('/').nth(3).unwrap_or_default().to_string())
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["heroes", "icons"]);
}

#[tokio::test]
async fn treats_a_404_image_list_as_no_images_instead_of_failing() {
    let _api = stub_api(vec![("/grids/game/1", grids())]);
    let result = scraper()
        .fetch(&game(), &candidate("1", "x", None), &settings(), None)
        .await
        .unwrap();
    assert_eq!(
        result.media,
        ScrapedMedia {
            cover: some("https://cdn2.steamgriddb.com/grid/tall.jpg"),
            ..ScrapedMedia::default()
        }
    );
}

#[tokio::test]
async fn reports_an_invalid_api_key_with_a_message_the_ui_can_show() {
    let _api = stub_api_with(vec![(
        "/search/autocomplete/Portal%202",
        401,
        json!({ "success": false, "errors": ["Unauthorized"] }),
    )]);
    let manual = Game {
        source: SourceId::Manual,
        external_id: "C:\\g\\portal2.exe".to_string(),
        platform_id: "pc".to_string(),
        ..game()
    };
    let err = scraper()
        .search(&manual, &settings(), None)
        .await
        .unwrap_err();
    let http = err.downcast_ref::<HttpError>().expect("an HttpError");
    assert_eq!(http.message, "SteamGridDB: invalid API key");
    assert_eq!(http.status, 401);
}

#[tokio::test]
async fn refuses_to_search_without_a_key_and_surfaces_api_level_failures() {
    let _api = stub_api(vec![(
        "/search/autocomplete/Portal%202",
        json!({ "success": false, "errors": ["Something broke"] }),
    )]);
    let scraper = scraper();
    let err = scraper
        .search(&game(), &settings_with(""), None)
        .await
        .unwrap_err();
    assert!(err
        .to_string()
        .contains("SteamGridDB: API key not configured"));
    let manual = Game {
        source: SourceId::Manual,
        platform_id: "pc".to_string(),
        ..game()
    };
    let err = scraper
        .search(&manual, &settings(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("SteamGridDB: Something broke"));
}

// --- pickImage ---

#[test]
fn prefers_the_documented_sizes_and_formats_then_the_api_order() {
    let images = |body: Value| -> Vec<SgdbImage> {
        body["data"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|image| SgdbImage::from_json(image).expect("an image"))
            .collect()
    };
    let id_of = |kind, images: &[SgdbImage]| pick_image(kind, images).map(|image| image.id);
    assert_eq!(id_of(ImageKind::Grids, &images(grids())), Some(2));
    assert_eq!(id_of(ImageKind::Heroes, &images(heroes())), Some(4));
    assert_eq!(id_of(ImageKind::Logos, &images(logos())), Some(6));
    assert_eq!(id_of(ImageKind::Icons, &images(icons())), Some(9));
    assert_eq!(id_of(ImageKind::Grids, &images(grids())[..1]), Some(1));
    assert_eq!(id_of(ImageKind::Grids, &[]), None);
}
