use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{
    Game, MediaKind, MetadataCandidate, ScraperId, ScrapersSettingsRegion,
    ScreenscraperCredentials, Settings,
};
use regex::Regex;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse, HttpError, RateLimiter};
use super::image_cache::{create_image_cache, CreateImageCacheDeps};
use super::screenscraper::{
    create_screen_scraper_scraper, map_screen_scraper_game, pick_by_region,
    MapScreenScraperGameOptions, ScreenScraperOptions, ScreenScraperScraper, SsGame, SsRegionText,
};
use super::types::Scraper;
use crate::logger::Logger;
use crate::util::hash::{hash_file, FileHashes, HashFileOptions};

const MEDIA: &str = "https://api.screenscraper.fr/api2/mediaJeu.php?devid=dev&devpassword=pw&softname=PlayOut-1.0&systemeid=1&jeuid=3&media=";
const ROM_NAME: &str = "Sonic The Hedgehog 2 (World).md";
const INFOS: &str = "/api2/jeuInfos.php";
const RECHERCHE: &str = "/api2/jeuRecherche.php";

/// jeuInfos.php JSON shape from docs/research/metadata-apis.md section 3.4.
fn jeu_fixture(rommd5: &str) -> Value {
    let media = |type_: &str, region: Option<&str>, format: &str| {
        let suffix = region.map(|r| format!("({r})")).unwrap_or_default();
        let mut out = json!({
            "type": type_, "parent": "jeu", "url": format!("{MEDIA}{type_}{suffix}"), "format": format
        });
        if let Some(region) = region {
            out["region"] = json!(region);
        }
        out
    };
    json!({
        "id": "3",
        "romid": "11",
        "notgame": "false",
        "noms": [
            { "region": "ss", "text": "Sonic The Hedgehog 2" },
            { "region": "us", "text": "Sonic the Hedgehog 2 (US name)" },
            { "region": "eu", "text": "Sonic the Hedgehog 2 (EU name)" },
            { "region": "jp", "text": "Sonic the Hedgehog 2 (JP name)" },
            { "region": "wor", "text": "Sonic the Hedgehog 2" }
        ],
        "cloneof": "0",
        "systeme": { "id": "1", "text": "Megadrive" },
        "editeur": { "id": "4", "text": "SEGA" },
        "developpeur": { "id": "5", "text": "Sonic Team" },
        "joueurs": { "text": "1-2" },
        "note": { "text": "17" },
        "synopsis": [
            { "langue": "fr", "text": "Sonic revient." },
            { "langue": "en", "text": "Sonic is back." }
        ],
        "classifications": [
            { "type": "ESRB", "text": "E" },
            { "type": "PEGI", "text": "3" }
        ],
        "dates": [
            { "region": "wor", "text": "1992-11-24" },
            { "region": "us", "text": "1992-11-21" },
            { "region": "eu", "text": "1992-11-24" },
            { "region": "jp", "text": "1992" }
        ],
        "genres": [
            {
                "id": "7",
                "principale": "1",
                "parentid": "0",
                "noms": [
                    { "langue": "en", "text": "Platform" },
                    { "langue": "fr", "text": "Plateforme" }
                ]
            },
            { "id": "8", "principale": "0", "parentid": "0", "noms": [{ "langue": "fr", "text": "Action" }] }
        ],
        "medias": [
            media("box-2D", Some("us"), "png"),
            media("box-2D", Some("eu"), "png"),
            media("box-2D-back", Some("us"), "png"),
            media("wheel", Some("wor"), "png"),
            media("wheel-hd", Some("wor"), "png"),
            media("fanart", None, "jpg"),
            media("mixrbv2", Some("wor"), "png"),
            media("ss", Some("wor"), "png"),
            media("sstitle", Some("wor"), "png"),
            media("video", None, "mp4")
        ],
        "rom": { "id": "11", "romfilename": ROM_NAME, "rommd5": rommd5, "romsize": "1048576" }
    })
}

/// The answer's envelope: `response` over an account record of `niveau`.
fn envelope_for(niveau: &str, response: Value) -> Value {
    let mut out = json!({
        "header": { "APIversion": "2", "success": "true" },
        "response": {
            "serveurs": {},
            "ssuser": {
                "id": "jeremy",
                "niveau": niveau,
                "maxthreads": "1",
                "requeststoday": "12",
                "maxrequestsperday": "10000"
            }
        }
    });
    for (key, value) in response.as_object().expect("an object") {
        out["response"][key] = value.clone();
    }
    out
}

fn envelope(response: Value) -> Value {
    envelope_for("1", response)
}

fn json_answer(body: Value) -> FetchResponse {
    FetchResponse {
        status: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: body.to_string().into_bytes(),
        ..Default::default()
    }
}

fn text(body: &str, status: u16) -> FetchResponse {
    FetchResponse {
        status,
        headers: vec![("content-type".to_string(), "text/html".to_string())],
        body: body.as_bytes().to_vec(),
        ..Default::default()
    }
}

fn not_found() -> FetchResponse {
    text("Erreur : Rom/Jeu non trouvée !", 404)
}

/// The stubbed `fetch` and the URLs it was asked for; dropping it removes the stub (`vi.unstubAllGlobals()`).
struct Api(Arc<Mutex<Vec<url::Url>>>);

impl Drop for Api {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

impl Api {
    fn count(&self) -> usize {
        self.0.lock().len()
    }

    fn paths(&self) -> Vec<String> {
        self.0.lock().iter().map(|u| u.path().to_string()).collect()
    }

    fn param(&self, call: usize, name: &str) -> Option<String> {
        self.0.lock()[call]
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    fn assert_param(&self, call: usize, name: &str, value: &str) {
        assert_eq!(self.param(call, name).as_deref(), Some(value), "{name}");
    }
}

/// Answer by the URL's path; `None` is ScreenScraper's 404.
fn stub_api(route: impl Fn(&str) -> Option<FetchResponse> + Send + Sync + 'static) -> Api {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let url = url::Url::parse(&request.url).expect("an absolute URL");
        let answer = route(url.path()).unwrap_or_else(not_found);
        recorded.lock().push(url);
        async move { Ok(answer) }.boxed()
    })));
    Api(calls)
}

fn stub_infos(answer: impl Fn() -> FetchResponse + Send + Sync + 'static) -> Api {
    stub_api(move |path| (path == INFOS).then(&answer))
}

fn settings() -> Settings {
    let mut s = default_settings();
    s.scrapers.screenscraper = ScreenscraperCredentials {
        dev_id: "dev".to_string(),
        dev_password: "pw".to_string(),
        user: "jeremy".to_string(),
        password: "secret".to_string(),
    };
    s
}

/// A temp folder with the ROM of the tests in it.
struct Fixture {
    dir: tempfile::TempDir,
    rom_path: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::Builder::new()
        .prefix("playout-ss-")
        .tempdir()
        .expect("a temp folder");
    let rom_path = dir.path().join(ROM_NAME);
    std::fs::write(&rom_path, vec![0x53u8; 4096]).expect("the ROM");
    Fixture { dir, rom_path }
}

impl Fixture {
    async fn hashes(&self) -> FileHashes {
        hash_file(&self.rom_path, HashFileOptions::default())
            .await
            .expect("hashes")
    }

    fn game(&self) -> Game {
        self.game_at(&self.rom_path, "Sonic The Hedgehog 2 (World)", "megadrive")
    }

    fn game_at(&self, rom_path: &Path, title: &str, platform_id: &str) -> Game {
        serde_json::from_value(json!({
            "id": "rom:megadrive:abc",
            "source": "rom",
            "externalId": ROM_NAME,
            "platformId": platform_id,
            "title": title,
            "sortTitle": "sonic the hedgehog 2",
            "installed": true,
            "romPath": rom_path,
            "launch": { "kind": "emulator", "systemId": "megadrive", "romPath": self.rom_path },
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
}

fn new_scraper() -> ScreenScraperScraper {
    create_screen_scraper_scraper(ScreenScraperOptions {
        limiter: Some(Arc::new(RateLimiter::new(10_000.0, 100.0))),
        log: Some(Logger::silent()),
        ..Default::default()
    })
}

fn candidate_3() -> MetadataCandidate {
    serde_json::from_value(
        json!({ "scraper": "screenscraper", "externalId": "3", "title": "Sonic 2" }),
    )
    .expect("a candidate")
}

fn matches(pattern: &str, text: &str) -> bool {
    Regex::new(pattern).expect("a regex").is_match(text)
}

// screenScraperScraper

#[test]
fn needs_developer_credentials_the_user_account_is_optional() {
    let scraper = new_scraper();
    assert_eq!(scraper.id(), ScraperId::Screenscraper);
    let mut s = settings();
    s.scrapers.screenscraper.user = String::new();
    s.scrapers.screenscraper.password = String::new();
    assert!(scraper.is_configured(&s));
    s.scrapers.screenscraper.dev_password = String::new();
    assert!(!scraper.is_configured(&s));
}

#[tokio::test]
async fn identifies_a_rom_by_crc_md5_sha1_size_and_caches_the_record_for_fetch() {
    let f = fixture();
    let hashes = f.hashes().await;
    let md5 = hashes.md5.clone();
    let api = stub_infos(move || json_answer(envelope(json!({ "jeu": jeu_fixture(&md5) }))));
    let scraper = new_scraper();
    let candidates = scraper
        .search(&f.game(), &settings(), None)
        .await
        .expect("candidates");
    assert_eq!(api.paths(), vec![INFOS]);
    for (name, value) in [
        ("devid", "dev"),
        ("devpassword", "pw"),
        ("softname", "PlayOut-1.0"),
        ("output", "json"),
        ("ssid", "jeremy"),
        ("sspassword", "secret"),
        ("systemeid", "1"),
        ("romtype", "rom"),
        ("romnom", ROM_NAME),
        ("romtaille", "4096"),
        ("crc", &hashes.crc32),
        ("md5", &hashes.md5),
        ("sha1", &hashes.sha1),
    ] {
        api.assert_param(0, name, value);
    }
    assert!(matches("^[0-9a-f]{32}$", &hashes.md5));
    assert!(matches("^[0-9a-f]{40}$", &hashes.sha1));
    assert!(matches("^[0-9a-f]{8}$", &hashes.crc32));
    assert_eq!(
        serde_json::to_value(&candidates).expect("json"),
        json!([{
            "scraper": "screenscraper",
            "byId": true,
            "externalId": "3",
            "title": "Sonic the Hedgehog 2 (US name)",
            "releaseDate": "1992-11-21",
            "platform": "Megadrive",
            "platformIds": [1],
            "cover": format!("{MEDIA}box-2D(us)&ssid=jeremy&sspassword=secret")
        }])
    );

    let result = scraper
        .fetch(&f.game(), &candidates[0], &settings(), None)
        .await
        .expect("a result");
    assert_eq!(api.count(), 1);
    assert_eq!(
        result.title.as_deref(),
        Some("Sonic the Hedgehog 2 (US name)")
    );
    assert_eq!(
        serde_json::to_value(&result.metadata).expect("json"),
        json!({
            "sources": { "screenscraper": "3" },
            "description": "Sonic is back.",
            "releaseDate": "1992-11-21",
            "developers": ["Sonic Team"],
            "publishers": ["SEGA"],
            "genres": ["Platform", "Action"],
            "rating": 85,
            "players": "1-2",
            "tags": ["ESRB E", "PEGI 3"]
        })
    );
    let with_user = |media: &str| format!("{MEDIA}{media}&ssid=jeremy&sspassword=secret");
    assert_eq!(result.media.cover, Some(with_user("box-2D(us)")));
    assert_eq!(result.media.hero, Some(with_user("fanart")));
    assert_eq!(result.media.logo, Some(with_user("wheel-hd(wor)")));
    assert_eq!(
        result.media.screenshots,
        Some(vec![with_user("ss(wor)"), with_user("sstitle(wor)")])
    );
    assert_eq!(result.media.icon, None);
    assert_eq!(result.media.video, None);
}

#[tokio::test]
async fn honours_the_region_preference_for_names_dates_and_media() {
    let f = fixture();
    let md5 = f.hashes().await.md5;
    let _api = stub_infos(move || json_answer(envelope(json!({ "jeu": jeu_fixture(&md5) }))));
    let scraper = new_scraper();
    let mut eu = settings();
    eu.scrapers.region = ScrapersSettingsRegion::Eu;
    eu.scrapers.screenscraper.user = String::new();
    eu.scrapers.screenscraper.password = String::new();
    let candidates = scraper
        .search(&f.game(), &eu, None)
        .await
        .expect("candidates");
    let candidate = &candidates[0];
    assert_eq!(candidate.title, "Sonic the Hedgehog 2 (EU name)");
    assert_eq!(candidate.release_date.as_deref(), Some("1992-11-24"));
    let cover = Some(format!("{MEDIA}box-2D(eu)"));
    assert_eq!(candidate.cover, cover);
    let result = scraper
        .fetch(&f.game(), candidate, &eu, None)
        .await
        .expect("a result");
    assert_eq!(result.media.cover, cover);
    assert_eq!(result.media.hero, Some(format!("{MEDIA}fanart")));
}

#[tokio::test]
async fn falls_back_to_a_name_search_when_the_hash_is_unknown_dropping_the_empty_placeholder_entry()
{
    let f = fixture();
    let api = stub_api(|path| {
        (path == RECHERCHE).then(|| {
            json_answer(envelope(
                json!({ "jeux": [jeu_fixture("ffffffffffffffffffffffffffffffff"), {}] }),
            ))
        })
    });
    let candidates = new_scraper()
        .search(&f.game(), &settings(), None)
        .await
        .expect("candidates");
    assert_eq!(api.paths(), vec![INFOS, RECHERCHE]);
    api.assert_param(1, "recherche", "Sonic The Hedgehog 2");
    api.assert_param(1, "systemeid", "1");
    assert_eq!(api.param(1, "crc"), None);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].external_id, "3");
}

#[tokio::test]
async fn searches_by_name_directly_for_playlists_directories_and_explicit_queries() {
    let f = fixture();
    let m3u = f.dir.path().join("Final Fantasy VII.m3u");
    std::fs::write(&m3u, "disc1.chd\n").expect("the playlist");
    let api =
        stub_api(|path| (path == RECHERCHE).then(|| json_answer(envelope(json!({ "jeux": [] })))));
    let scraper = new_scraper();
    let s = settings();
    let playlist = f.game_at(&m3u, "Final Fantasy VII (USA)", "psx");
    let folder = f.game_at(f.dir.path(), "Shadow of the Colossus", "ps3");
    scraper.search(&playlist, &s, None).await.expect("answer");
    scraper.search(&folder, &s, None).await.expect("answer");
    scraper
        .search(&f.game(), &s, Some("sonic 3"))
        .await
        .expect("answer");
    assert_eq!(api.paths(), vec![RECHERCHE; 3]);
    api.assert_param(0, "recherche", "Final Fantasy VII");
    api.assert_param(0, "systemeid", "57");
    api.assert_param(1, "recherche", "Shadow of the Colossus");
    api.assert_param(2, "recherche", "sonic 3");
}

#[tokio::test]
async fn returns_no_candidates_for_a_name_search_that_finds_nothing() {
    let f = fixture();
    let _api = stub_api(|_| None);
    let candidates = new_scraper()
        .search(&f.game(), &settings(), Some("nothing here"))
        .await
        .expect("no failure");
    assert_eq!(candidates, Vec::new());
}

#[tokio::test]
async fn fetches_by_game_id_when_the_record_is_not_cached() {
    let f = fixture();
    let api = stub_infos(|| json_answer(envelope(json!({ "jeu": jeu_fixture("00") }))));
    let result = new_scraper()
        .fetch(&f.game(), &candidate_3(), &settings(), None)
        .await
        .expect("a result");
    assert_eq!(api.count(), 1);
    api.assert_param(0, "gameid", "3");
    api.assert_param(0, "systemeid", "1");
    assert_eq!(api.param(0, "md5"), None);
    assert_eq!(result.metadata.publishers, Some(vec!["SEGA".to_string()]));
}

#[tokio::test]
async fn maps_login_and_quota_errors_to_messages_without_leaking_credentials() {
    async fn failure(answer: impl Fn() -> FetchResponse + Send + Sync + 'static) -> HttpError {
        let f = fixture();
        let _api = stub_infos(answer);
        new_scraper()
            .search(&f.game(), &settings(), None)
            .await
            .expect_err("a failure")
            .downcast::<HttpError>()
            .expect("an HttpError")
    }
    let err = failure(|| {
        text(
            "Erreur de login : Verifier vos identifiants developpeur !",
            403,
        )
    })
    .await;
    assert_eq!(err.message, "ScreenScraper: invalid developer credentials");
    assert!(!err.url.contains("pw"), "{}", err.url);
    assert!(!err.url.contains("secret"), "{}", err.url);
    assert!(err.url.contains("devpassword=***"), "{}", err.url);

    let quota = failure(|| text("Quota depasse", 430)).await;
    assert_eq!(quota.message, "ScreenScraper: daily request quota exceeded");

    let login =
        failure(|| json_answer(envelope_for("0", json!({ "jeu": jeu_fixture("00") })))).await;
    assert_eq!(
        login.message,
        "ScreenScraper: invalid user name or password"
    );

    let closed = failure(|| text("API fermee", 423)).await;
    assert_eq!(closed.message, "ScreenScraper: API closed for maintenance");
}

#[tokio::test]
async fn downloads_media_through_the_same_thread_gate_as_the_api_calls() {
    // mediaJeu.php counts against the account's thread limit (metadata-apis.md 3.6: 429 "thread limits reached"),
    // so a media download must wait while a jeuInfos call holds the only slot of a non-contributor account.
    let f = fixture();
    let paths: Arc<Mutex<Vec<String>>> = Arc::default();
    let (release_info, info_answer) = oneshot::channel::<FetchResponse>();
    let info_answer = Mutex::new(Some(info_answer));
    let recorded = paths.clone();
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let url = url::Url::parse(&request.url).expect("an absolute URL");
        recorded.lock().push(url.path().to_string());
        if url.path().ends_with("jeuInfos.php") {
            let answer = info_answer.lock().take().expect("one jeuInfos call");
            return async move { Ok(answer.await?) }.boxed();
        }
        async move {
            Ok(FetchResponse {
                status: 200,
                headers: vec![("content-type".to_string(), "image/png".to_string())],
                body: vec![1; 256],
                ..Default::default()
            })
        }
        .boxed()
    })));
    let _api = Api(Arc::default());

    let scraper = Arc::new(new_scraper());
    let policy = scraper.media_policy().expect("a media policy");
    assert!(policy.gate.is_some());
    let info = tokio::spawn({
        let (scraper, game) = (scraper.clone(), f.game());
        async move {
            scraper
                .fetch(&game, &candidate_3(), &settings(), None)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(*paths.lock(), vec![INFOS]);

    let cache = Arc::new(create_image_cache(CreateImageCacheDeps {
        dir: f.dir.path().join("media"),
        log: Logger::silent(),
    }));
    let download = tokio::spawn({
        let cache = cache.clone();
        async move {
            cache
                .import_remote(
                    "rom:megadrive:abc",
                    MediaKind::Cover,
                    &format!("{MEDIA}box-2D(us)&ssid=jeremy&sspassword=secret"),
                    None,
                    Some(&policy),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(*paths.lock(), vec![INFOS]);
    release_info
        .send(json_answer(envelope(json!({ "jeu": jeu_fixture("00") }))))
        .expect("the call waits");
    let result = info.await.expect("the task").expect("a result");
    assert_eq!(result.metadata.publishers, Some(vec!["SEGA".to_string()]));
    let url = download.await.expect("the task").expect("a media URL");
    assert!(
        matches(r"^media://cache/rom_megadrive_abc/cover\.png\?v=\d+$", &url),
        "{url}"
    );
    assert_eq!(*paths.lock(), vec![INFOS, "/api2/mediaJeu.php"]);
}

#[tokio::test]
async fn refuses_to_run_without_developer_credentials() {
    let f = fixture();
    let api = stub_api(|_| None);
    let mut s = settings();
    s.scrapers.screenscraper.dev_id = String::new();
    let err = new_scraper()
        .search(&f.game(), &s, None)
        .await
        .expect_err("a failure");
    assert_eq!(
        err.to_string(),
        "ScreenScraper: developer credentials not configured"
    );
    assert_eq!(api.count(), 0);
}

// mapScreenScraperGame / pickByRegion

#[test]
fn walks_the_region_chain_and_falls_back_to_region_less_and_first_entries() {
    let item = |region: Option<&str>, text: &str| SsRegionText {
        region: region.map(str::to_string),
        text: Some(text.to_string()),
    };
    let picked = |items: &[SsRegionText], regions: &[&str]| {
        pick_by_region(Some(items), regions).and_then(|i| i.text.clone())
    };
    let items = [
        item(Some("jp"), "jp"),
        item(Some("eu"), "eu"),
        item(None, "none"),
    ];
    assert_eq!(picked(&items, &["us", "wor", "eu"]).as_deref(), Some("eu"));
    assert_eq!(picked(&items, &["us"]).as_deref(), Some("none"));
    assert_eq!(picked(&items[..1], &["us"]).as_deref(), Some("jp"));
    assert_eq!(picked(&[], &["us"]), None);
}

#[test]
fn maps_sparse_records_numeric_ratings_and_odd_dates_defensively() {
    let prefs = MapScreenScraperGameOptions {
        region: "us".to_string(),
        language: "en".to_string(),
        ..Default::default()
    };
    let map = |jeu: Value| {
        let jeu: SsGame = serde_json::from_value(jeu).expect("a record");
        map_screen_scraper_game(&jeu, &prefs)
    };
    let result = map(json!({
        "id": 9,
        "noms": [{ "region": "wor", "text": "Game" }],
        "note": { "text": "20" },
        "dates": [{ "region": "wor", "text": "about 1998" }]
    }));
    assert_eq!(result.title.as_deref(), Some("Game"));
    assert_eq!(
        serde_json::to_value(&result.metadata).expect("json"),
        json!({ "sources": { "screenscraper": "9" }, "rating": 100, "releaseDate": "1998" })
    );
    assert_eq!(result.media.cover, None);
    assert_eq!(result.media.hero, None);
    assert_eq!(result.media.logo, None);
    assert_eq!(result.media.icon, None);
    assert_eq!(result.media.screenshots, None);
    assert_eq!(result.media.video, None);
    let unrated = map(json!({ "id": 1, "note": { "text": "0" } }));
    assert_eq!(unrated.metadata.rating, None);
}
