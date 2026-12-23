// Port of src/main/scrapers/igdb.test.ts. The TS stubbed the global `fetch`; here http.rs's transport seam is stubbed.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;
use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, GameMetadata, MetadataCandidate, ScraperId, Settings};
use regex::Regex;
use serde_json::{json, Value};

use super::candidate_match::{pick_candidate, ConsoleHint};
use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse, HttpError, RateLimiter};
use super::igdb::{
    apicalypse_string, create_igdb_scraper, igdb_image_url, is_igdb_login_rejected, map_igdb_game,
    IgdbOptions, IgdbScraper,
};
use super::igdb_login::{create_igdb_login, IgdbLogin};
use super::types::Scraper;
use crate::logger::Logger;

const TOKEN_URL: &str = "https://id.twitch.tv/oauth2/token";
const GAMES_URL: &str = "https://api.igdb.com/v4/games";
const LOGOS_URL: &str = "https://api.igdb.com/v4/logos";

/// Shapes follow the field lists in docs/research/metadata-apis.md section 2.4.
fn search_result() -> Value {
    json!([
        { "id": 99, "name": "Super Mario World Bundle", "game_type": 3 },
        {
            "id": 1070,
            "name": "Super Mario World",
            "slug": "super-mario-world",
            "first_release_date": 659577600,
            "platforms": [{ "id": 19, "name": "Super Nintendo Entertainment System" }],
            "cover": { "id": 1, "image_id": "co1xyz" },
            "game_type": 0
        },
        { "id": 1071, "name": "Super Mario World", "version_title": "Game Boy Advance version", "game_type": 11 }
    ])
}

fn full_game() -> Value {
    json!([{
        "id": 1070,
        "name": "Super Mario World",
        "summary": "Mario's quest to save Princess Toadstool across Dinosaur Land.",
        "storyline": "Bowser kidnaps the princess again.",
        "first_release_date": 659577600,
        "total_rating": 92.4,
        "aggregated_rating": 90,
        "rating": 93.1,
        "url": "https://www.igdb.com/games/super-mario-world",
        "genres": [{ "id": 8, "name": "Platform" }],
        "themes": [{ "id": 1, "name": "Action" }],
        "game_modes": [
            { "id": 1, "name": "Single player" },
            { "id": 2, "name": "Multiplayer" }
        ],
        "player_perspectives": [{ "id": 4, "name": "Side view" }],
        "multiplayer_modes": [{ "offlinemax": 2, "offlinecoopmax": 0 }],
        "cover": { "id": 1, "image_id": "co1xyz", "width": 528, "height": 748 },
        "artworks": [
            { "id": 2, "image_id": "ar_tall", "width": 600, "height": 900 },
            { "id": 3, "image_id": "ar_wide", "width": 1920, "height": 1080 }
        ],
        "screenshots": [
            { "id": 4, "image_id": "sc1" },
            { "id": 5, "image_id": "sc2" }
        ],
        "involved_companies": [
            { "company": { "id": 70, "name": "Nintendo" }, "developer": true, "publisher": true },
            { "company": { "id": 71, "name": "Nintendo EAD" }, "developer": true, "publisher": false }
        ],
        "release_dates": [{ "date": 659577600 }],
        "platforms": [{ "id": 19, "name": "Super Nintendo Entertainment System" }]
    }])
}

fn logo() -> Value {
    json!([{ "id": 9, "image_id": "lg1", "width": 800, "height": 300 }])
}

fn json_answer(body: &Value, status: u16) -> FetchResponse {
    FetchResponse {
        status,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: body.to_string().into_bytes(),
        ..Default::default()
    }
}

type Handler =
    Arc<dyn Fn(&FetchRequest) -> BoxFuture<'static, FetchResponse> + Send + Sync + 'static>;

/// `() => json(body, status)`
fn answers(body: Value, status: u16) -> Handler {
    Arc::new(move |_| {
        let answer = json_answer(&body, status);
        async move { answer }.boxed()
    })
}

fn token_for(value: &str, expires_in: i64) -> Handler {
    answers(
        json!({ "access_token": value, "expires_in": expires_in, "token_type": "bearer" }),
        200,
    )
}

fn token(value: &str) -> Handler {
    token_for(value, 5587808)
}

fn body_of(call: &FetchRequest) -> String {
    String::from_utf8_lossy(call.body.as_deref().unwrap_or_default()).into_owned()
}

fn form_value(call: &FetchRequest, name: &str) -> Option<String> {
    url::form_urlencoded::parse(body_of(call).as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// The installed stub: the requests it saw. Dropping it removes the stub (`vi.unstubAllGlobals()`).
struct Api {
    calls: Arc<Mutex<Vec<FetchRequest>>>,
}

impl Api {
    fn calls(&self) -> Vec<FetchRequest> {
        self.calls.lock().clone()
    }

    fn count(&self, url: &str) -> usize {
        self.calls.lock().iter().filter(|c| c.url == url).count()
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// Stub fetch with per-URL handlers, each a queue consumed call by call; the last one goes on answering.
fn stub_api(routes: Vec<(&str, Vec<Handler>)>) -> Api {
    let routes: HashMap<String, VecDeque<Handler>> = routes
        .into_iter()
        .map(|(url, handlers)| (url.to_string(), handlers.into()))
        .collect();
    let routes = Mutex::new(routes);
    let calls: Arc<Mutex<Vec<FetchRequest>>> = Arc::default();
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        recorded.lock().push(request.clone());
        let handler = routes.lock().get_mut(&request.url).and_then(|queue| {
            if queue.len() > 1 {
                queue.pop_front()
            } else {
                queue.front().cloned()
            }
        });
        let answer = match handler {
            Some(handler) => handler(&request),
            None => {
                let missing = json_answer(&json!([{ "title": "Not Found" }]), 404);
                async move { missing }.boxed()
            }
        };
        async move { Ok(answer.await) }.boxed()
    })));
    Api { calls }
}

fn settings_with(client_id: &str, client_secret: &str) -> Settings {
    let mut s = default_settings();
    s.scrapers.igdb.client_id = client_id.to_string();
    s.scrapers.igdb.client_secret = client_secret.to_string();
    s
}

fn settings() -> Settings {
    settings_with("cid", "csecret")
}

fn game_with(overrides: Value) -> Game {
    let mut game = json!({
        "id": "rom:snes:abc",
        "source": "rom",
        "externalId": "Super Mario World (USA).sfc",
        "platformId": "snes",
        "title": "Super Mario World (USA)",
        "sortTitle": "super mario world",
        "installed": true,
        "romPath": "D:\\roms\\snes\\Super Mario World (USA).sfc",
        "launch": {
            "kind": "emulator",
            "systemId": "snes",
            "romPath": "D:\\roms\\snes\\Super Mario World (USA).sfc"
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
    });
    for (key, value) in overrides.as_object().expect("an object") {
        game[key] = value.clone();
    }
    serde_json::from_value(game).expect("a game")
}

fn game() -> Game {
    game_with(json!({}))
}

fn candidate(external_id: &str, title: &str) -> MetadataCandidate {
    serde_json::from_value(json!({ "scraper": "igdb", "externalId": external_id, "title": title }))
        .expect("a candidate")
}

fn new_scraper_with(login: Option<IgdbLogin>) -> IgdbScraper {
    create_igdb_scraper(IgdbOptions {
        limiter: Some(Arc::new(RateLimiter::new(10_000.0, 100.0))),
        log: Some(Logger::silent()),
        login,
        ..Default::default()
    })
}

fn new_scraper() -> IgdbScraper {
    new_scraper_with(None)
}

fn http(err: &anyhow::Error) -> &HttpError {
    err.downcast_ref::<HttpError>().expect("an HttpError")
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).expect("regex").is_match(text)
}

async fn assert_login_rejected(scraper: &IgdbScraper) {
    let err = scraper
        .search(&game(), &settings(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("login rejected"), "{err}");
}

fn refused_secret() -> Handler {
    answers(
        json!({ "status": 403, "message": "invalid client secret" }),
        403,
    )
}

// --- igdbScraper -----------------------------------------------------------------------------------------------------

#[test]
fn needs_both_a_client_id_and_a_secret() {
    let scraper = new_scraper();
    assert_eq!(scraper.id(), ScraperId::Igdb);
    assert!(!scraper.is_configured(&settings_with("", "")));
    assert!(!scraper.is_configured(&settings_with("cid", "")));
    assert!(scraper.is_configured(&settings()));
}

#[tokio::test]
async fn fetches_one_client_credentials_token_caches_it_and_sends_apicalypse_queries_with_the_igdb_headers(
) {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(search_result(), 200)]),
    ]);
    let scraper = new_scraper();
    let first = scraper.search(&game(), &settings(), None).await.unwrap();
    scraper.search(&game(), &settings(), None).await.unwrap();
    assert_eq!(api.count(TOKEN_URL), 1);
    let calls = api.calls();
    let token_call = &calls[0];
    assert_eq!(token_call.method, "POST");
    assert_eq!(form_value(token_call, "client_id").as_deref(), Some("cid"));
    assert_eq!(
        form_value(token_call, "client_secret").as_deref(),
        Some("csecret")
    );
    assert_eq!(
        form_value(token_call, "grant_type").as_deref(),
        Some("client_credentials")
    );
    assert!(!token_call.url.contains("csecret"));

    let search = &calls[1];
    assert_eq!(search.url, GAMES_URL);
    assert_eq!(search.method, "POST");
    assert_eq!(search.header("client-id"), Some("cid"));
    assert_eq!(search.header("authorization"), Some("Bearer tok1"));
    assert_eq!(search.header("content-type"), Some("text/plain"));
    let body = body_of(search);
    assert!(body.contains("search \"Super Mario World\";"));
    assert!(body.contains("where platforms = (19);"));
    assert!(body.starts_with("fields name,slug,first_release_date,platforms.name,cover.image_id,game_type,version_title,version_parent,alternative_names.name; "));
    assert!(body.ends_with("limit 15;"));

    let ids: Vec<&str> = first.iter().map(|c| c.external_id.as_str()).collect();
    assert_eq!(ids, ["1070", "1071", "99"]);
    assert_eq!(
        serde_json::to_value(&first[0]).unwrap(),
        json!({
            "scraper": "igdb",
            "externalId": "1070",
            "title": "Super Mario World",
            "releaseDate": "1990-11-26",
            "platform": "Super Nintendo Entertainment System",
            "platformIds": [19],
            "cover": "https://images.igdb.com/igdb/image/upload/t_cover_big/co1xyz.jpg"
        })
    );
    assert_eq!(
        first[1].title,
        "Super Mario World (Game Boy Advance version)"
    );
}

#[tokio::test]
async fn uses_the_pc_platform_for_store_games_no_platform_filter_for_unknown_systems_and_the_explicit_query(
) {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(json!([]), 200)]),
    ]);
    let scraper = new_scraper();
    let portal = game_with(json!({
        "id": "steam:620",
        "source": "steam",
        "externalId": "620",
        "platformId": "steam",
        "title": "Portal 2"
    }));
    scraper.search(&portal, &settings(), None).await.unwrap();
    let unknown = game_with(json!({ "platformId": "unknownsys" }));
    scraper
        .search(&unknown, &settings(), Some("Zelda \"Link\""))
        .await
        .unwrap();
    let calls = api.calls();
    assert!(body_of(&calls[1]).contains("search \"Portal 2\"; where platforms = (6);"));
    assert!(body_of(&calls[2]).contains("search \"Zelda Link\"; limit 15;"));
    assert!(!body_of(&calls[2]).contains("where"));
}

#[tokio::test]
async fn maps_a_full_game_record_to_metadata_and_media_urls() {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(full_game(), 200)]),
        (LOGOS_URL, vec![answers(logo(), 200)]),
    ]);
    let result = new_scraper()
        .fetch(
            &game(),
            &candidate("1070", "Super Mario World"),
            &settings(),
            None,
        )
        .await
        .unwrap();
    let calls = api.calls();
    assert!(body_of(&calls[1]).contains("where id = 1070;"));
    assert!(body_of(&calls[1]).contains("involved_companies.company.name"));
    assert_eq!(calls[2].url, LOGOS_URL);
    assert_eq!(
        body_of(&calls[2]),
        "fields image_id,width,height; where game = 1070; limit 1;"
    );
    assert_eq!(result.title.as_deref(), Some("Super Mario World"));
    let expected: GameMetadata = serde_json::from_value(json!({
        "sources": { "igdb": "1070" },
        "description": "Mario's quest to save Princess Toadstool across Dinosaur Land.",
        "releaseDate": "1990-11-26",
        "developers": ["Nintendo", "Nintendo EAD"],
        "publishers": ["Nintendo"],
        "genres": ["Platform"],
        "tags": ["Action", "Single player", "Multiplayer", "Side view"],
        "rating": 92,
        "players": "1-2",
        "links": { "website": "https://www.igdb.com/games/super-mario-world" }
    }))
    .unwrap();
    assert_eq!(result.metadata, expected);
    let media = result.media;
    assert_eq!(
        media.cover.as_deref(),
        Some("https://images.igdb.com/igdb/image/upload/t_cover_big_2x/co1xyz.jpg")
    );
    assert_eq!(
        media.hero.as_deref(),
        Some("https://images.igdb.com/igdb/image/upload/t_1080p/ar_wide.jpg")
    );
    assert_eq!(
        media.screenshots,
        Some(vec![
            "https://images.igdb.com/igdb/image/upload/t_screenshot_huge/sc1.jpg".to_string(),
            "https://images.igdb.com/igdb/image/upload/t_screenshot_huge/sc2.jpg".to_string()
        ])
    );
    assert_eq!(
        media.logo.as_deref(),
        Some("https://images.igdb.com/igdb/image/upload/t_1080p/lg1.png")
    );
    assert!(media.icon.is_none() && media.video.is_none());
}

#[test]
fn maps_sparse_records_without_inventing_fields() {
    let record = serde_json::from_value(json!({
        "id": 5,
        "name": "Mystery",
        "storyline": "Only a storyline.",
        "game_modes": [{ "name": "Single player" }],
        "screenshots": [{ "image_id": "sc9" }]
    }))
    .unwrap();
    let result = map_igdb_game(&record, None);
    let expected: GameMetadata = serde_json::from_value(json!({
        "sources": { "igdb": "5" },
        "description": "Only a storyline.",
        "tags": ["Single player"],
        "players": "1"
    }))
    .unwrap();
    assert_eq!(result.metadata, expected);
    let media = result.media;
    assert_eq!(media.hero, Some(igdb_image_url("sc9", "t_1080p", None)));
    assert_eq!(
        media.screenshots,
        Some(vec![igdb_image_url("sc9", "t_screenshot_huge", None)])
    );
    assert!(media.cover.is_none() && media.logo.is_none());
    assert!(media.icon.is_none() && media.video.is_none());
}

#[tokio::test]
async fn stops_asking_for_logos_once_the_endpoint_answers_4xx() {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(full_game(), 200)]),
        (
            LOGOS_URL,
            vec![answers(json!([{ "title": "Not Found" }]), 404)],
        ),
    ]);
    let scraper = new_scraper();
    let candidate = candidate("1070", "Super Mario World");
    let result = scraper
        .fetch(&game(), &candidate, &settings(), None)
        .await
        .unwrap();
    assert!(result.media.logo.is_none());
    assert!(result.media.cover.is_some());
    scraper
        .fetch(&game(), &candidate, &settings(), None)
        .await
        .unwrap();
    assert_eq!(api.count(LOGOS_URL), 1);
}

#[tokio::test]
async fn refreshes_the_token_once_when_the_api_answers_401() {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1"), token("tok2")]),
        (
            GAMES_URL,
            vec![
                answers(json!({ "message": "Authorization Failure" }), 401),
                answers(search_result(), 200),
            ],
        ),
    ]);
    let candidates = new_scraper()
        .search(&game(), &settings(), None)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 3);
    let calls = api.calls();
    let urls: Vec<&str> = calls.iter().map(|c| c.url.as_str()).collect();
    assert_eq!(urls, [TOKEN_URL, GAMES_URL, TOKEN_URL, GAMES_URL]);
    assert_eq!(calls[3].header("authorization"), Some("Bearer tok2"));
}

#[tokio::test]
async fn reports_bad_credentials_from_the_token_endpoint_and_from_the_api() {
    let api = stub_api(vec![(TOKEN_URL, vec![refused_secret()])]);
    let err = new_scraper()
        .search(&game(), &settings(), None)
        .await
        .unwrap_err();
    assert!(is_igdb_login_rejected(&err));
    assert!(http(&err).message.starts_with("IGDB: login rejected"));
    assert!(err.to_string().starts_with("IGDB: login rejected"));
    assert!(!http(&err).url.contains("csecret"));
    drop(api);

    let _api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (
            GAMES_URL,
            vec![answers(json!({ "message": "Authorization Failure" }), 401)],
        ),
    ]);
    let again = new_scraper()
        .search(&game(), &settings(), None)
        .await
        .unwrap_err();
    assert_eq!(http(&again).message, "IGDB: invalid client id or secret");
}

#[tokio::test]
async fn keeps_the_old_wording_for_a_4xx_token_answer_that_is_not_twitchs_own_no_json_message_and_remembers_nothing(
) {
    let html: Handler = Arc::new(|_| {
        async {
            FetchResponse {
                status: 403,
                body: b"<html>denied</html>".to_vec(),
                ..Default::default()
            }
        }
        .boxed()
    });
    let api = stub_api(vec![(TOKEN_URL, vec![html])]);
    let scraper = new_scraper();
    for _ in 0..2 {
        let err = scraper
            .search(&game(), &settings(), None)
            .await
            .unwrap_err();
        assert_eq!(http(&err).message, "IGDB: invalid client id or secret");
        assert!(!is_igdb_login_rejected(&err));
    }
    assert!(!scraper.login_rejected(&settings()));
    assert_eq!(api.count(TOKEN_URL), 2);
}

#[tokio::test]
async fn remembers_a_refused_login_no_further_request_with_those_credentials_for_any_caller() {
    let api = stub_api(vec![(TOKEN_URL, vec![refused_secret()])]);
    let login = create_igdb_login(None);
    let changes = Arc::new(AtomicUsize::new(0));
    let seen = changes.clone();
    let _unsubscribe = login.on_change(move || {
        seen.fetch_add(1, Ordering::SeqCst);
    });
    let scraper = new_scraper_with(Some(login));
    assert!(scraper.available());
    assert_login_rejected(&scraper).await;
    assert!(scraper.login_rejected(&settings()));
    assert!(!scraper.available());
    assert_eq!(changes.load(Ordering::SeqCst), 1);
    // The search, the token itself (review scores, the cover lane) and the query path: none asks Twitch again.
    assert_login_rejected(&scraper).await;
    let err = scraper.token(&settings()).await.unwrap_err();
    assert!(err.to_string().contains("login rejected"));
    let err = scraper
        .query::<Value>(&settings(), "games", "fields id;")
        .await
        .unwrap_err();
    assert!(is_igdb_login_rejected(&err));
    assert_eq!(http(&err).status, 403);
    assert_eq!(api.calls().len(), 1);
    assert_eq!(changes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn also_remembers_twitchs_400_invalid_client_an_unknown_client_id() {
    let api = stub_api(vec![(
        TOKEN_URL,
        vec![answers(
            json!({ "status": 400, "message": "invalid client" }),
            400,
        )],
    )]);
    let scraper = new_scraper_with(Some(create_igdb_login(None)));
    assert_login_rejected(&scraper).await;
    assert_login_rejected(&scraper).await;
    assert_eq!(api.calls().len(), 1);
}

#[tokio::test]
async fn asks_again_with_other_credentials_and_after_the_refusal_is_cleared_or_accepted() {
    let api = stub_api(vec![
        (
            TOKEN_URL,
            vec![refused_secret(), token("tok-new"), token("tok-again")],
        ),
        (GAMES_URL, vec![answers(json!([]), 200)]),
    ]);
    let login = create_igdb_login(None);
    let scraper = new_scraper_with(Some(login.clone()));
    assert_login_rejected(&scraper).await;
    // New credentials are not refused: their first request goes out and its token lifts nothing (nothing of theirs).
    let new = settings_with("cid", "new-secret");
    assert!(!scraper.login_rejected(&new));
    scraper.search(&game(), &new, None).await.unwrap();
    assert!(scraper.available());
    // The old ones are still refused until cleared (the app clears on a credentials change) or accepted.
    assert!(scraper.login_rejected(&settings()));
    assert!(login.accept("cid", "csecret"));
    assert!(!scraper.login_rejected(&settings()));
    scraper.search(&game(), &settings(), None).await.unwrap();
    assert_eq!(api.count(TOKEN_URL), 3);
}

#[tokio::test]
async fn never_hands_a_refusal_of_the_old_credentials_still_in_flight_to_a_caller_with_new_ones() {
    let (answer_old, held) = tokio::sync::oneshot::channel::<FetchResponse>();
    let held = Mutex::new(Some(held));
    let handler: Handler = Arc::new(move |call| {
        if body_of(call).contains("client_secret=old") {
            let held = held.lock().take().expect("one request with the old secret");
            async move { held.await.expect("the held answer") }.boxed()
        } else {
            let answer = json_answer(
                &json!({ "access_token": "tok-new", "expires_in": 5587808 }),
                200,
            );
            async move { answer }.boxed()
        }
    });
    let api = stub_api(vec![(TOKEN_URL, vec![handler])]);
    let login = create_igdb_login(None);
    let scraper = new_scraper_with(Some(login.clone()));
    let (old_settings, new_settings) = (settings_with("cid", "old"), settings_with("cid", "new"));
    // Polled in order: the old credentials' request is in flight before the new ones are asked about.
    let (old, new, ()) = tokio::join!(
        scraper.token(&old_settings),
        scraper.token(&new_settings),
        async {
            let _ = answer_old.send(json_answer(
                &json!({ "status": 403, "message": "invalid client secret" }),
                403,
            ));
        }
    );
    assert!(is_igdb_login_rejected(&old.unwrap_err()));
    assert_eq!(new.unwrap(), "tok-new");
    assert_eq!(api.count(TOKEN_URL), 2);
    assert!(login.is_rejected("cid", "old"));
    assert!(!login.is_rejected("cid", "new"));
}

#[tokio::test]
async fn shares_one_token_request_between_callers_with_the_same_credentials() {
    let api = stub_api(vec![(TOKEN_URL, vec![token("tok1")])]);
    let scraper = new_scraper();
    let settings = settings();
    let (a, b) = tokio::join!(scraper.token(&settings), scraper.token(&settings));
    assert_eq!((a.unwrap(), b.unwrap()), ("tok1".into(), "tok1".into()));
    assert_eq!(api.calls().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn keeps_retrying_after_a_server_error_no_refusal_remembered() {
    // PORT-NOTE: the TS handed the first search's outcome to `isIgdbLoginRejected` whether it failed or not.
    let api = stub_api(vec![
        (
            TOKEN_URL,
            vec![answers(json!({ "message": "oops" }), 500), token("tok1")],
        ),
        (GAMES_URL, vec![answers(json!([]), 200)]),
    ]);
    let scraper = new_scraper_with(Some(create_igdb_login(None)));
    let first = scraper.search(&game(), &settings(), None).await;
    assert!(!first.as_ref().err().is_some_and(is_igdb_login_rejected));
    assert!(!scraper.login_rejected(&settings()));
    scraper.search(&game(), &settings(), None).await.unwrap();
    assert!(api.count(TOKEN_URL) >= 2);
}

#[tokio::test]
async fn re_requests_the_token_when_the_credentials_change_or_it_expires() {
    let api = stub_api(vec![
        (
            TOKEN_URL,
            vec![token_for("tok1", 30), token("tok2"), token("tok3")],
        ),
        (GAMES_URL, vec![answers(json!([]), 200)]),
    ]);
    let scraper = new_scraper();
    scraper.search(&game(), &settings(), None).await.unwrap();
    // expires_in 30 s is inside the safety margin, so the next call needs a new token
    scraper.search(&game(), &settings(), None).await.unwrap();
    scraper
        .search(&game(), &settings_with("other", "secret2"), None)
        .await
        .unwrap();
    assert_eq!(api.count(TOKEN_URL), 3);
}

#[tokio::test]
async fn rejects_a_non_numeric_id_without_calling_the_api() {
    let api = stub_api(vec![]);
    let err = new_scraper()
        .fetch(&game(), &candidate("abc; fields *", "x"), &settings(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("invalid game id"));
    assert!(api.calls().is_empty());
}

// --- igdbScraper: a game and the records of its editions ---------------------------------------------------------------

/// The Switch game and its editions as IGDB lists them: each edition a main game (type 0) with `version_parent`.
fn zelda() -> Vec<Value> {
    vec![
        json!({
            "id": 134231,
            "name": "The Legend of Zelda: Link's Awakening - Limited Edition",
            "first_release_date": 1568937600,
            "platforms": [{ "id": 130, "name": "Nintendo Switch" }],
            "game_type": 0,
            "version_parent": 113113,
            "version_title": "Limited Edition"
        }),
        json!({
            "id": 134232,
            "name": "The Legend of Zelda: Link's Awakening",
            "first_release_date": 1568937600,
            "platforms": [{ "id": 130, "name": "Nintendo Switch" }],
            "game_type": 0,
            "version_parent": 113113,
            "version_title": "Dreamer Edition"
        }),
        json!({
            "id": 113113,
            "name": "The Legend of Zelda: Link's Awakening",
            "first_release_date": 1568937600,
            "platforms": [{ "id": 130, "name": "Nintendo Switch" }],
            "game_type": 8
        }),
    ]
}

fn zelda_rom() -> Game {
    game_with(json!({
        "id": "rom:switch:zelda",
        "externalId": "switch/Super XCI/Other/The Legend of Zelda Link's Awakening [01006BB00C6F0000] [v131072] (1G+1U).xci",
        "platformId": "switch",
        "title": "The Legend of Zelda Link's Awakening"
    }))
}

#[tokio::test]
async fn lists_the_game_before_its_editions_names_an_edition_once_and_gives_the_platform_ids() {
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(json!(zelda()), 200)]),
    ]);
    let candidates = new_scraper()
        .search(&zelda_rom(), &settings(), None)
        .await
        .unwrap();
    assert!(body_of(&api.calls()[1]).contains("where platforms = (130);"));
    let found: Vec<(&str, &str)> = candidates
        .iter()
        .map(|c| (c.external_id.as_str(), c.title.as_str()))
        .collect();
    assert_eq!(
        found,
        [
            ("113113", "The Legend of Zelda: Link's Awakening"),
            (
                "134231",
                "The Legend of Zelda: Link's Awakening - Limited Edition"
            ),
            (
                "134232",
                "The Legend of Zelda: Link's Awakening (Dreamer Edition)"
            )
        ]
    );
    assert_eq!(candidates[0].platform_ids, Some(vec![130]));
}

#[tokio::test]
async fn is_matched_to_the_game_itself_also_when_igdb_gives_no_version_parent_and_lists_the_edition_first(
) {
    let mut plain = zelda();
    for record in &mut plain {
        record
            .as_object_mut()
            .expect("an object")
            .remove("version_parent");
    }
    let _api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![answers(json!(plain), 200)]),
    ]);
    let rom = zelda_rom();
    let candidates = new_scraper().search(&rom, &settings(), None).await.unwrap();
    assert_eq!(candidates[0].external_id, "134231");
    for year in [None, Some(2019)] {
        let on = ConsoleHint {
            platform_id: Some(130),
            ..Default::default()
        };
        assert_eq!(
            pick_candidate(&candidates, &rom.title, year, Some(on)).map(|c| c.external_id),
            Some("113113".to_string())
        );
    }
}

#[tokio::test]
async fn gives_the_titles_of_recorded_ids_as_a_search_would_500_ids_a_request() {
    let handler: Handler = Arc::new(|call| {
        let records = if body_of(call).contains("134231") {
            let zelda = zelda();
            json!([
                zelda[0],
                zelda[2],
                { "id": 99, "name": "Super Mario World Bundle", "game_type": 3 },
                { "id": 1071, "name": "Super Mario World", "version_title": "GBA version", "game_type": 11 }
            ])
        } else {
            json!([])
        };
        let answer = json_answer(&records, 200);
        async move { answer }.boxed()
    });
    let api = stub_api(vec![
        (TOKEN_URL, vec![token("tok1")]),
        (GAMES_URL, vec![handler]),
    ]);
    let mut ids: Vec<String> = ["134231", "113113", "99", "1071", "x; drop", "134231"]
        .map(String::from)
        .to_vec();
    ids.extend((0..500).map(|i| (900_000 + i).to_string()));
    let records = new_scraper()
        .records_of(&ids, &settings())
        .await
        .expect("recordsOf")
        .unwrap();
    let bodies: Vec<String> = api.calls()[1..].iter().map(body_of).collect();
    assert_eq!(bodies.len(), 2);
    assert!(bodies
        .iter()
        .all(|b| matches(r"^fields name,version_title;", b)));
    assert!(bodies[0].contains("where id = (134231,113113,99,1071,900000,"));
    assert!(bodies[0].ends_with("limit 500;"));
    assert!(!bodies[0].contains("drop"));
    let mut titles: Vec<(&str, &str)> = records
        .iter()
        .map(|(id, record)| (id.as_str(), record.title.as_str()))
        .collect();
    titles.sort_unstable();
    assert_eq!(
        titles,
        [
            ("1071", "Super Mario World (GBA version)"),
            ("113113", "The Legend of Zelda: Link's Awakening"),
            (
                "134231",
                "The Legend of Zelda: Link's Awakening - Limited Edition"
            ),
            ("99", "Super Mario World Bundle")
        ]
    );
}

// --- apicalypseString --------------------------------------------------------------------------------------------------

#[test]
fn removes_quotes_backslashes_and_control_characters() {
    assert_eq!(apicalypse_string("Portal \"2\" \\ test\n"), "Portal 2 test");
    assert_eq!(apicalypse_string("  Half-Life:  Alyx "), "Half-Life: Alyx");
}
