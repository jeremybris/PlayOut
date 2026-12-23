// Port of src/main/scrapers/steam-store.test.ts.
//
// PORT-NOTE: `vi.stubGlobal('fetch')` is `set_fetch_for_tests`, and the mocked RateLimiter is `paced` (steam_store.rs:
// no waits in test builds). The transport stub, the page cache and its clock are per thread, one per test.

use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    AchievementsInfo, AchievementsInfoListItem, Game, GameMetadataLinks, MetadataCandidate,
    ScraperId, SteamScreenshot,
};
use regex::Regex;
use serde_json::{json, Value};

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse};
use super::steam_store::*;

/// Trimmed from the live appdetails response for app 620 (docs/research/metadata-apis.md §5.1).
fn portal_2_json() -> Value {
    json!({
        "type": "game",
        "name": "Portal 2",
        "steam_appid": 620,
        "required_age": 0,
        "is_free": false,
        "short_description": "The &quot;Perpetual Testing Initiative&quot; has been expanded to allow you to design co-op puzzles for you and your friends!",
        "about_the_game": "Portal 2 draws from the award-winning formula of innovative gameplay, story, and music that earned the original Portal over 70 industry accolades and created a cult following.<br><br>\t\t\t\t\t\t\t\t\t\tThe single-player portion of Portal 2 introduces a cast of dynamic new characters, a host of fresh puzzle elements, and a much larger set of devious test chambers.<br>\t\t\t\t\t\t\t\t\t\t<br>\t\t\t\t\t\t\t\t\t\tThe game’s two-player cooperative mode features its own entirely separate campaign.<h2 class=\"bb_tag\">Key Features</h2><ul class=\"bb_ul\"><li>Extensive single player<br></li><li>Complete two-person co-op</li></ul>",
        "detailed_description": "<strong>Fallback</strong> text",
        "header_image": "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/faffc0f560786e2f05104a8d2fac837c6969bf13/header.jpg?t=1790187113",
        "website": "http://www.thinkwithportals.com/",
        "developers": ["Valve"],
        "publishers": ["Valve"],
        "metacritic": { "score": 95, "url": "https://www.metacritic.com/game/pc/portal-2?ftag=MCD-06-10aaa1f" },
        "categories": [
            { "id": 2, "description": "Single-player" },
            { "id": 1, "description": "Multi-player" },
            { "id": 9, "description": "Co-op" },
            { "id": 22, "description": "Steam Achievements" },
            { "id": 51, "description": "Steam Workshop" },
            { "id": 30, "description": "Steam Workshop" }
        ],
        "genres": [
            { "id": "1", "description": "Action" },
            { "id": "25", "description": "Adventure" }
        ],
        "screenshots": [
            {
                "id": 0,
                "path_thumbnail": "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/ss_f3f6787d74739d3b2ec8a484b5c994b3d31ef325.600x338.jpg?t=1790187113",
                "path_full": "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/ss_f3f6787d74739d3b2ec8a484b5c994b3d31ef325.1920x1080.jpg?t=1790187113"
            },
            {
                "id": 1,
                "path_thumbnail": "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/ss_6a4f5afdaa98402de9cf0b59fed27bab3256a6f4.600x338.jpg?t=1790187113",
                "path_full": "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/620/ss_6a4f5afdaa98402de9cf0b59fed27bab3256a6f4.1920x1080.jpg?t=1790187113"
            }
        ],
        "movies": [
            {
                "id": 5787,
                "name": "Portal 2 E3 Demo (Excursion Funnels)",
                "mp4": {
                    "480": "https://video.akamai.steamstatic.com/store_trailers/620/movie480.mp4",
                    "max": "https://video.akamai.steamstatic.com/store_trailers/620/movie_max.mp4"
                },
                "webm": {
                    "480": "https://video.akamai.steamstatic.com/store_trailers/620/movie480.webm",
                    "max": "https://video.akamai.steamstatic.com/store_trailers/620/movie_max.webm"
                }
            }
        ],
        "achievements": { "total": 51 },
        "release_date": { "coming_soon": false, "date": "Apr 18, 2011" },
        "background": "https://store.akamai.steamstatic.com/images/storepagebackground/app/620?t=1790187113"
    })
}

fn portal_2() -> SteamAppDetails {
    serde_json::from_value(portal_2_json()).expect("the appdetails block")
}

/// The game of the TS tests with fields replaced; a `null` override removes the field.
fn game(overrides: Value) -> Game {
    let mut value = json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2",
        "sortTitle": "portal 2",
        "installed": true,
        "launch": { "kind": "uri", "uri": "steam://rungameid/620" },
        "tracking": { "mode": "installDir", "installDir": "C:\\Steam\\steamapps\\common\\Portal 2" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-10-29T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": { "steamAppId": 620 }
    });
    let fields = value.as_object_mut().expect("an object");
    for (key, over) in overrides.as_object().expect("overrides") {
        if over.is_null() {
            fields.remove(key);
        } else {
            fields.insert(key.clone(), over.clone());
        }
    }
    serde_json::from_value(value).expect("a valid game record")
}

fn portal_candidate() -> MetadataCandidate {
    serde_json::from_value(json!({ "scraper": "steam", "externalId": "620", "title": "Portal 2" }))
        .expect("a candidate")
}

#[derive(Clone)]
struct Call {
    url: String,
    method: String,
}

/// The installed stub; dropping it is the TS `afterEach` / `beforeEach` (stub gone, caches cleared).
struct Stub {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl Stub {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().clone()
    }

    fn count(&self, matches: impl Fn(&Call) -> bool) -> usize {
        self.calls().iter().filter(|call| matches(call)).count()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
        set_steam_now_for_tests(None);
        clear_steam_caches();
    }
}

/// fetch stub answering through `route` (status, body); `None`: 404. Records every request.
fn stub_with(route: impl Fn(&Call) -> Option<(u16, Value)> + Send + Sync + 'static) -> Stub {
    clear_steam_caches();
    let calls: Arc<Mutex<Vec<Call>>> = Arc::default();
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let call = Call {
            url: request.url.clone(),
            method: request.method.to_uppercase(),
        };
        recorded.lock().push(call.clone());
        let (status, body) = route(&call).unwrap_or((404, json!("not found")));
        let response = FetchResponse {
            status,
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: match body {
                Value::Null => Vec::new(),
                Value::String(text) => text.into_bytes(),
                other => other.to_string().into_bytes(),
            },
            ..Default::default()
        };
        async move { Ok(response) }.boxed()
    })));
    Stub { calls }
}

/// fetch stub keyed by URL prefix (+ method for HEAD checks); the first matching key answers.
fn stub_fetch(routes: Vec<(String, u16, Value)>) -> Stub {
    stub_with(move |call| {
        let head = call.method == "HEAD";
        routes
            .iter()
            .find(|(key, _, _)| match key.strip_prefix("HEAD ") {
                Some(prefix) => head && call.url.starts_with(prefix),
                None => !head && call.url.starts_with(key.as_str()),
            })
            .map(|(_, status, body)| (*status, body.clone()))
    })
}

const APPDETAILS: &str = "https://store.steampowered.com/api/appdetails?appids=620";
const CDN: &str = "https://cdn.cloudflare.steamstatic.com/steam/apps/620/";
const SCHEMA: &str = "https://api.steampowered.com/ISteamUserStats/GetSchemaForGame/v2/";
const PLAYER: &str = "https://api.steampowered.com/ISteamUserStats/GetPlayerAchievements/v1/";

fn portal_page() -> (String, u16, Value) {
    (
        APPDETAILS.to_string(),
        200,
        json!({ "620": { "success": true, "data": portal_2_json() } }),
    )
}

fn head(file: &str, status: u16) -> (String, u16, Value) {
    (format!("HEAD {CDN}{file}"), status, Value::Null)
}

fn cdn(file: &str) -> Option<String> {
    Some(format!("{CDN}{file}"))
}

fn is_page(call: &Call) -> bool {
    call.url.starts_with(APPDETAILS)
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).expect("a pattern").is_match(text)
}

// --- text helpers ---

#[test]
fn decodes_entities_and_flattens_store_html_into_paragraphs() {
    assert_eq!(
        decode_html_entities("&quot;a&quot; &amp; &#39;b&#39; &#x41; &eacute; &unknown;"),
        "\"a\" & 'b' A é &unknown;"
    );
    let text = html_to_text(portal_2().about_the_game.as_deref()).expect("a text");
    assert!(!matches(r"<[^>]+>", &text));
    assert!(!text.contains('\t'));
    assert!(text.starts_with("Portal 2 draws from the award-winning formula"));
    assert!(text.contains("\n\nThe single-player portion of Portal 2"));
    assert!(text.contains("Key Features\n"));
    assert!(text.contains("\u{2022} Extensive single player"));
    assert!(text.contains("\u{2022} Complete two-person co-op"));
    assert!(!matches(r"\n{3,}", &text));
    assert_eq!(html_to_text(Some("")), None);
    assert_eq!(html_to_text(Some("<p>&nbsp;</p>")), None);
}

#[test]
fn masks_credentials_in_urls_and_messages() {
    assert_eq!(
        redact_secrets("https://api.steampowered.com/x/?key=ABC123&steamid=7656&appid=620"),
        "https://api.steampowered.com/x/?key=***&steamid=***&appid=620"
    );
    assert_eq!(
        redact_secrets("Authorization: Bearer abc.def-ghi failed"),
        "Authorization: Bearer *** failed"
    );
    assert_eq!(
        redact_secrets("devpassword=pw&ssid=me&sspassword=secret"),
        "devpassword=***&ssid=***&sspassword=***"
    );
    assert_eq!(redact_secrets("monkey=1 donkey=2"), "monkey=1 donkey=2");
}

#[test]
fn parses_the_release_date_strings_steam_uses() {
    for (text, expected) in [
        ("Apr 18, 2011", Some("2011-04-18")),
        ("Dec 9, 2020", Some("2020-12-09")),
        ("18 Apr, 2011", Some("2011-04-18")),
        ("September 3, 2019", Some("2019-09-03")),
        ("Apr 2011", Some("2011-04")),
        ("2011", Some("2011")),
        ("Q4 2026", Some("2026")),
        ("Coming soon", None),
        ("", None),
    ] {
        assert_eq!(
            parse_steam_release_date(Some(text)).as_deref(),
            expected,
            "{text}"
        );
    }
    assert_eq!(parse_steam_release_date(None), None);
}

#[test]
fn finds_the_steam_app_id_of_a_game() {
    let id = |overrides: Value| steam_app_id_of(&game(overrides));
    assert_eq!(id(json!({})), Some(620));
    assert_eq!(id(json!({ "extra": { "steamAppId": "440" } })), Some(440));
    assert_eq!(id(json!({ "extra": null })), Some(620));
    assert_eq!(
        id(json!({ "source": "epic", "externalId": "abc", "extra": null })),
        None
    );
    assert_eq!(
        id(json!({ "source": "epic", "externalId": "abc", "extra": { "steamAppId": 1091500 } })),
        Some(1091500)
    );
    assert_eq!(
        id(json!({ "extra": { "steamAppId": "nope" }, "source": "manual", "externalId": "x" })),
        None
    );
}

// --- map_steam_app_details ---

#[test]
fn maps_the_appdetails_block_to_metadata_and_cdn_art() {
    let result = map_steam_app_details(620, &portal_2());
    assert_eq!(result.title.as_deref(), Some("Portal 2"));
    let metadata = &result.metadata;
    assert_eq!(
        metadata.short_description.as_deref(),
        Some("The \"Perpetual Testing Initiative\" has been expanded to allow you to design co-op puzzles for you and your friends!")
    );
    assert!(metadata
        .description
        .as_deref()
        .is_some_and(|d| d.starts_with("Portal 2 draws from")));
    assert_eq!(metadata.release_date.as_deref(), Some("2011-04-18"));
    let list = |items: &[&str]| Some(items.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(metadata.developers, list(&["Valve"]));
    assert_eq!(metadata.publishers, list(&["Valve"]));
    assert_eq!(metadata.genres, list(&["Action", "Adventure"]));
    assert_eq!(
        metadata.tags,
        list(&[
            "Single-player",
            "Multi-player",
            "Co-op",
            "Steam Achievements",
            "Steam Workshop"
        ])
    );
    assert_eq!(metadata.rating, Some(95.0));
    assert_eq!(
        metadata.links,
        Some(GameMetadataLinks {
            store: Some("https://store.steampowered.com/app/620".to_string()),
            website: Some("http://www.thinkwithportals.com/".to_string()),
        })
    );
    assert_eq!(
        serde_json::to_value(&metadata.sources).expect("json"),
        json!({ "steam": "620" })
    );
    assert_eq!(result.media.cover, cdn("library_600x900_2x.jpg"));
    assert_eq!(result.media.hero, cdn("library_hero.jpg"));
    assert_eq!(result.media.logo, cdn("logo.png"));
    let screenshots = result.media.screenshots.expect("screenshots");
    assert_eq!(screenshots.len(), 2);
    assert!(screenshots[0].contains("1920x1080.jpg"));
    assert_eq!(
        result.media.video.as_deref(),
        Some("https://video.akamai.steamstatic.com/store_trailers/620/movie_max.mp4")
    );
}

#[test]
fn falls_back_to_detailed_description_and_tolerates_missing_blocks() {
    let data: SteamAppDetails = serde_json::from_value(json!({
        "name": "Bare",
        "about_the_game": "",
        "detailed_description": "<strong>Fallback</strong> text",
        "metacritic": {}
    }))
    .expect("appdetails");
    let result = map_steam_app_details(1, &data);
    assert_eq!(
        result.metadata.description.as_deref(),
        Some("Fallback text")
    );
    assert_eq!(result.metadata.rating, None);
    assert_eq!(result.metadata.release_date, None);
    assert_eq!(result.metadata.developers, Some(vec![]));
    assert_eq!(
        result.metadata.links,
        Some(GameMetadataLinks {
            store: Some("https://store.steampowered.com/app/1".to_string()),
            website: None,
        })
    );
    assert_eq!(result.media.screenshots, Some(vec![]));
    assert_eq!(result.media.video, None);
}

// --- steamStoreScraper ---

#[tokio::test(start_paused = true)]
async fn returns_one_candidate_for_steam_games_and_nothing_otherwise() {
    let stub = stub_fetch(vec![portal_page()]);
    let settings = default_settings();
    let candidates = STEAM_STORE_SCRAPER
        .search(&game(json!({})), &settings, None)
        .await
        .expect("candidates");
    assert_eq!(
        candidates,
        vec![MetadataCandidate {
            scraper: ScraperId::Steam,
            by_id: Some(true),
            external_id: "620".to_string(),
            title: "Portal 2".to_string(),
            alt_titles: None,
            release_date: Some("2011-04-18".to_string()),
            platform: Some("PC".to_string()),
            platform_ids: None,
            cover: cdn("library_600x900.jpg"),
        }]
    );
    let epic = game(json!({ "source": "epic", "externalId": "x", "extra": null }));
    assert_eq!(
        STEAM_STORE_SCRAPER
            .search(&epic, &settings, None)
            .await
            .expect("no candidates"),
        vec![]
    );
    // Query-based search is impossible without a key; the app id stays authoritative.
    let queried = STEAM_STORE_SCRAPER
        .search(&game(json!({})), &settings, Some("something else"))
        .await
        .expect("candidates");
    assert_eq!(queried.len(), 1);
    assert_eq!(stub.count(is_page), 1);
}

#[tokio::test(start_paused = true)]
async fn returns_no_candidate_when_steam_has_no_store_page() {
    let _stub = stub_fetch(vec![(
        APPDETAILS.to_string(),
        200,
        json!({ "620": { "success": false } }),
    )]);
    let settings = default_settings();
    assert_eq!(
        STEAM_STORE_SCRAPER
            .search(&game(json!({})), &settings, None)
            .await
            .expect("no candidates"),
        vec![]
    );
    let err = STEAM_STORE_SCRAPER
        .fetch(&game(json!({})), &portal_candidate(), &settings, None)
        .await
        .err()
        .expect("an error");
    assert!(err.to_string().contains("no store page"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn verifies_the_cdn_art_with_head_requests_and_falls_back_to_the_smaller_files() {
    let stub = stub_fetch(vec![
        portal_page(),
        head("library_600x900_2x.jpg", 404),
        head("library_600x900.jpg", 200),
        head("library_hero.jpg", 404),
        head("header.jpg", 200),
        head("logo.png", 404),
    ]);
    let result = STEAM_STORE_SCRAPER
        .fetch(
            &game(json!({})),
            &portal_candidate(),
            &default_settings(),
            None,
        )
        .await
        .expect("a result");
    assert_eq!(result.media.cover, cdn("library_600x900.jpg"));
    assert_eq!(result.media.hero, cdn("header.jpg"));
    assert_eq!(result.media.logo, None);
    assert!(result
        .metadata
        .description
        .is_some_and(|d| d.contains("Portal 2 draws")));
    let mut heads: Vec<String> = stub
        .calls()
        .iter()
        .filter(|c| c.method == "HEAD")
        .map(|c| c.url[CDN.len()..].to_string())
        .collect();
    heads.sort();
    assert_eq!(
        heads,
        [
            "header.jpg",
            "library_600x900.jpg",
            "library_600x900_2x.jpg",
            "library_hero.jpg",
            "logo.png"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn keeps_the_full_size_art_when_the_cdn_serves_it_and_caches_appdetails() {
    let stub = stub_fetch(vec![portal_page(), head("", 200)]);
    let settings = default_settings();
    STEAM_STORE_SCRAPER
        .search(&game(json!({})), &settings, None)
        .await
        .expect("candidates");
    let result = STEAM_STORE_SCRAPER
        .fetch(&game(json!({})), &portal_candidate(), &settings, None)
        .await
        .expect("a result");
    assert_eq!(result.media.cover, cdn("library_600x900_2x.jpg"));
    assert_eq!(result.media.hero, cdn("library_hero.jpg"));
    assert_eq!(result.media.logo, cdn("logo.png"));
    assert_eq!(stub.count(is_page), 1);
    assert_eq!(stub.count(|c| c.method == "HEAD"), 3);
}

// --- the appdetails cache ---

#[test]
fn keeps_only_the_fields_playout_reads_the_description_as_text_and_the_storage_figure() {
    let mut page = portal_2_json();
    page["pc_requirements"] =
        json!({ "minimum": "<strong>Storage:</strong> 8 GB available space" });
    let page: SteamAppDetails = serde_json::from_value(page).expect("appdetails");
    let trimmed = trim_app_details(&page);
    assert_eq!(trimmed.about_the_game, None);
    assert_eq!(trimmed.detailed_description, None);
    assert_eq!(trimmed.pc_requirements, None);
    assert_eq!(trimmed.background, None);
    assert_eq!(trimmed.header_image, None);
    assert_eq!(
        steam_storage_requirement(&trimmed),
        Some(8 * 1024_i64.pow(3))
    );
    // Mapping the trimmed page gives what mapping the whole page gives.
    let from_trimmed = map_steam_app_details(620, &trimmed);
    let from_whole = map_steam_app_details(620, &portal_2());
    assert_eq!(from_trimmed.title, from_whole.title);
    assert_eq!(from_trimmed.metadata, from_whole.metadata);
    assert_eq!(from_trimmed.media.cover, from_whole.media.cover);
    assert_eq!(from_trimmed.media.hero, from_whole.media.hero);
    assert_eq!(from_trimmed.media.logo, from_whole.media.logo);
    assert_eq!(from_trimmed.media.icon, from_whole.media.icon);
    assert_eq!(from_trimmed.media.screenshots, from_whole.media.screenshots);
    assert_eq!(from_trimmed.media.video, from_whole.media.video);
    assert_eq!(
        steam_screenshots_of(&trimmed),
        steam_screenshots_of(&portal_2())
    );
    // PORT-NOTE: TS checked it is the very same object; here an equal copy.
    assert_eq!(trim_app_details(&trimmed), trimmed);
    // Only the fallback description: kept as text all the same.
    let fallback = trim_app_details(&SteamAppDetails {
        about_the_game: None,
        ..portal_2()
    });
    assert_eq!(
        map_steam_app_details(620, &fallback)
            .metadata
            .description
            .as_deref(),
        Some("Fallback text")
    );
}

#[tokio::test(start_paused = true)]
async fn serves_a_metadata_fetch_after_a_screenshot_read_whole() {
    let stub = stub_fetch(vec![portal_page(), head("", 200)]);
    // The screenshot pass reads the page first (steam_screenshots.rs).
    let page = load_steam_app_details(620)
        .await
        .expect("an answer")
        .expect("a page");
    assert_eq!(steam_screenshots_of(&page).len(), 2);
    let result = STEAM_STORE_SCRAPER
        .fetch(
            &game(json!({})),
            &portal_candidate(),
            &default_settings(),
            None,
        )
        .await
        .expect("a result");
    assert_eq!(stub.count(is_page), 1);
    let description = result.metadata.description.expect("a description");
    assert!(description.contains("Portal 2 draws"));
    assert!(description.contains("• Complete two-person co-op"));
    assert_eq!(result.metadata.rating, Some(95.0));
    assert_eq!(
        result
            .metadata
            .links
            .and_then(|links| links.website)
            .as_deref(),
        Some("http://www.thinkwithportals.com/")
    );
    assert_eq!(
        result.media.video.as_deref(),
        Some("https://video.akamai.steamstatic.com/store_trailers/620/movie_max.mp4")
    );
    assert_eq!(
        result.metadata.genres,
        Some(vec!["Action".to_string(), "Adventure".to_string()])
    );
    assert_eq!(result.metadata.release_date.as_deref(), Some("2011-04-18"));
}

fn at(iso: &str) -> Option<i64> {
    Some(
        chrono::DateTime::parse_from_rfc3339(iso)
            .expect("a date")
            .timestamp_millis(),
    )
}

/// TS: `holds at most ${APPDETAILS_CACHE_MAX} pages and sweeps expired ones on the next read`.
#[tokio::test(start_paused = true)]
async fn holds_at_most_50_pages_and_sweeps_expired_ones_on_the_next_read() {
    let stub = stub_with(|call| {
        let url = url::Url::parse(&call.url).ok()?;
        let id = url
            .query_pairs()
            .find(|(key, _)| key == "appids")?
            .1
            .into_owned();
        let mut body = serde_json::Map::new();
        body.insert(
            id.clone(),
            json!({ "success": true, "data": { "name": id } }),
        );
        Some((200, Value::Object(body)))
    });
    set_steam_now_for_tests(at("2026-12-01T00:00:00Z"));
    let max = APPDETAILS_CACHE_MAX as i64;
    for id in 1..=max + 10 {
        load_steam_app_details(id).await.expect("an answer");
    }
    assert_eq!(steam_cache_size(), APPDETAILS_CACHE_MAX);
    // The newest pages stay cached; the oldest were let go.
    let asked = stub.calls().len();
    load_steam_app_details(max + 10).await.expect("an answer");
    assert_eq!(stub.calls().len(), asked);
    load_steam_app_details(1).await.expect("an answer");
    assert_eq!(stub.calls().len(), asked + 1);
    // A day later every page has expired: the next read leaves only itself.
    set_steam_now_for_tests(at("2026-12-02T00:00:01Z"));
    load_steam_app_details(9999).await.expect("an answer");
    assert_eq!(steam_cache_size(), 1);
}

// --- Steam Web API helpers ---

#[tokio::test(start_paused = true)]
async fn reads_the_current_player_count_and_returns_null_for_unknown_apps() {
    let players =
        "https://api.steampowered.com/ISteamUserStats/GetNumberOfCurrentPlayers/v1/?appid=";
    let _stub = stub_fetch(vec![
        (
            format!("{players}620"),
            200,
            json!({ "response": { "player_count": 1796, "result": 1 } }),
        ),
        (
            format!("{players}999999999"),
            404,
            json!({ "response": { "result": 42 } }),
        ),
    ]);
    assert_eq!(steam_current_players(620).await, Some(1796));
    assert_eq!(steam_current_players(999_999_999).await, None);
    assert_eq!(steam_current_players(0).await, None);
}

#[tokio::test(start_paused = true)]
async fn merges_the_achievement_schema_with_the_player_progress() {
    let stub = stub_fetch(vec![
        (
            SCHEMA.to_string(),
            200,
            json!({
                "game": {
                    "gameName": "Portal 2",
                    "availableGameStats": {
                        "achievements": [
                            {
                                "name": "ACH.SURVIVE_CONTAINER_RIDE",
                                "defaultvalue": 0,
                                "displayName": "Wake Up Call",
                                "hidden": 0,
                                "description": "Survive the manual override",
                                "icon": "https://cdn/a.jpg",
                                "icongray": "https://cdn/a_gray.jpg"
                            },
                            {
                                "name": "ACH.LASER",
                                "defaultvalue": 0,
                                "displayName": "Undiscouraged",
                                "hidden": 1,
                                "icon": "https://cdn/b.jpg",
                                "icongray": "https://cdn/b_gray.jpg"
                            }
                        ]
                    }
                }
            }),
        ),
        (
            PLAYER.to_string(),
            200,
            json!({
                "playerstats": {
                    "steamID": "76561198000000101",
                    "gameName": "Portal 2",
                    "achievements": [
                        {
                            "apiname": "ACH.SURVIVE_CONTAINER_RIDE",
                            "achieved": 1,
                            "unlocktime": 1303084800,
                            "name": "Wake Up Call"
                        },
                        { "apiname": "ACH.LASER", "achieved": 0, "unlocktime": 0, "name": "Undiscouraged" }
                    ],
                    "success": true
                }
            }),
        ),
    ]);
    let info = steam_achievements(620, "KEY123", "76561198000000101").await;
    assert_eq!(
        info,
        Some(AchievementsInfo {
            total: 2,
            unlocked: 1,
            list: vec![
                AchievementsInfoListItem {
                    id: "ACH.SURVIVE_CONTAINER_RIDE".to_string(),
                    name: "Wake Up Call".to_string(),
                    description: Some("Survive the manual override".to_string()),
                    unlocked: true,
                    unlocked_at: Some("2011-04-18T00:00:00.000Z".to_string()),
                    icon: Some("https://cdn/a.jpg".to_string()),
                    hidden: Some(false),
                    ..Default::default()
                },
                AchievementsInfoListItem {
                    id: "ACH.LASER".to_string(),
                    name: "Undiscouraged".to_string(),
                    icon: Some("https://cdn/b_gray.jpg".to_string()),
                    hidden: Some(true),
                    ..Default::default()
                },
            ],
            ..Default::default()
        })
    );
    let urls: Vec<String> = stub.calls().into_iter().map(|c| c.url).collect();
    assert_eq!(
        urls,
        [
            format!("{SCHEMA}?key=KEY123&appid=620&l=english"),
            format!("{PLAYER}?key=KEY123&steamid=76561198000000101&appid=620&l=english"),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn returns_null_without_keys_without_achievements_or_for_a_private_profile() {
    assert_eq!(steam_achievements(620, "", "7656").await, None);
    assert_eq!(steam_achievements(620, "k", "  ").await, None);
    let stub = stub_fetch(vec![(
        SCHEMA.to_string(),
        200,
        json!({ "game": { "gameName": "No stats" } }),
    )]);
    assert_eq!(steam_achievements(620, "k", "7656").await, None);
    assert_eq!(stub.calls().len(), 1);
    drop(stub);

    let _stub = stub_fetch(vec![
        (
            SCHEMA.to_string(),
            200,
            json!({ "game": { "availableGameStats": { "achievements": [{ "name": "A", "displayName": "A" }] } } }),
        ),
        (
            PLAYER.to_string(),
            403,
            json!({ "playerstats": { "error": "Profile is not public", "success": false } }),
        ),
    ]);
    assert_eq!(steam_achievements(620, "k", "7656").await, None);
}

// --- steamScreenshotsOf ---

#[test]
fn lists_every_store_screenshot_in_order_the_thumbnail_and_the_full_size() {
    let data: SteamAppDetails = serde_json::from_value(json!({
        "screenshots": [
            {
                "id": 0,
                "path_thumbnail": "https://cdn/a.600x338.jpg",
                "path_full": "https://cdn/a.1920x1080.jpg"
            },
            { "id": 1, "path_full": "https://cdn/b.1920x1080.jpg" },
            { "id": 2, "path_thumbnail": "https://cdn/c.600x338.jpg" },
            { "id": 3 }
        ]
    }))
    .expect("appdetails");
    let shot = |thumbnail: &str, full: &str| SteamScreenshot {
        thumbnail: thumbnail.to_string(),
        full: full.to_string(),
        ..Default::default()
    };
    assert_eq!(
        steam_screenshots_of(&data),
        vec![
            shot("https://cdn/a.600x338.jpg", "https://cdn/a.1920x1080.jpg"),
            shot("https://cdn/b.1920x1080.jpg", "https://cdn/b.1920x1080.jpg"),
            shot("https://cdn/c.600x338.jpg", "https://cdn/c.600x338.jpg"),
        ]
    );
    assert_eq!(steam_screenshots_of(&SteamAppDetails::default()), vec![]);
}
