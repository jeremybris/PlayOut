// Port of src/main/scrapers/gog-api.test.ts. The module's rate limiter never waits in test builds (the original mocked
// the class the same way), and `fetch` is stubbed through scrapers::http's test seam.

use std::sync::Arc;

use futures::FutureExt;
use parking_lot::Mutex;
use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, GameMetadataLinks, MetadataCandidate, ScraperId};
use serde_json::{json, Value};

use super::gog_api::{
    clear_gog_caches, games_db_image_url, gog_date_part, gog_product_id_of, map_gog_product,
    GamesDbImage, GamesDbImageExt, GamesDbRelease, GogProduct, GogV2Game, GOG_SCRAPER,
};
use super::http::{set_fetch_for_tests, FetchRequest, FetchResponse};

// Trimmed from the live responses for The Witcher: Enhanced Edition (docs/research/metadata-apis.md §7).
fn product_json() -> Value {
    json!({
        "id": 1207658924,
        "title": "The Witcher: Enhanced Edition",
        "slug": "the_witcher",
        "game_type": "game",
        "release_date": "2011-05-09T23:00:00+0200",
        "images": {
            "background": "//images-2.gog-statics.com/c73009d18e964448b9704ad9d69a7c68bab5f8a10df410254bb511f2f9198a3a.jpg",
            "logo": "//images-1.gog-statics.com/37d4a208d1f5bb0e163da540ac894ba46a7d566ede31aaaefc74bbcd46ebd190_glx_logo.jpg",
            "logo2x": "//images-2.gog-statics.com/37d4a208d1f5bb0e163da540ac894ba46a7d566ede31aaaefc74bbcd46ebd190_glx_logo_2x.jpg",
            "sidebarIcon": "//images-3.gog-statics.com/82ecfe17e7c3fa7fe3252664927ba9b0014ca17039d8ec1b46275677ab7a7898_sbicon.png",
            "icon": "//images-4.gog-statics.com/82ecfe17e7c3fa7fe3252664927ba9b0014ca17039d8ec1b46275677ab7a7898.png"
        },
        "links": { "product_card": "https://www.gog.com/game/the_witcher" },
        "description": {
            "lead": "\n\n<p>\nThe Witcher is a role-playing game set in a dark fantasy world where moral ambiguity reigns. <br>\n<br>\nBecome The Witcher, Geralt of Rivia.",
            "full": "\n\n<p>\nThe Witcher is a role-playing game set in a dark fantasy world where moral ambiguity reigns. <br>\n<br>\nBecome The Witcher, Geralt of Rivia. <br>\n<br>\n<video muted loop preload=\"auto\" autoplay=\"autoplay\"><source src=\"https://items.gog.com/the_witcher/W1_2-2e-gif-bd8f7.mp4\" type=\"video/mp4\"></video><br>\n<ul><li>Over 80 hours of gameplay</li></ul>",
            "whats_cool_about_it": ""
        },
        "screenshots": [
            {
                "image_id": "84aa9ca13d2dbbaaf9208d54690b015ec15643c021ada3f3d66f080ab2430047",
                "formatter_template_url": "https://images-2.gog-statics.com/84aa9ca13d2dbbaaf9208d54690b015ec15643c021ada3f3d66f080ab2430047_{formatter}.png",
                "formatted_images": [
                    {
                        "formatter_name": "ggvgt",
                        "image_url": "https://images-3.gog-statics.com/84aa9ca13d2dbbaaf9208d54690b015ec15643c021ada3f3d66f080ab2430047_ggvgt.jpg"
                    },
                    {
                        "formatter_name": "ggvgl_2x",
                        "image_url": "https://images-3.gog-statics.com/84aa9ca13d2dbbaaf9208d54690b015ec15643c021ada3f3d66f080ab2430047_ggvgl_2x.jpg"
                    }
                ]
            },
            {
                "image_id": "second",
                "formatter_template_url": "https://images-2.gog-statics.com/second_{formatter}.png"
            }
        ]
    })
}

fn release_json() -> Value {
    json!({
        "first_release_date": "2007-10-26T00:00:00+0000",
        "title": { "*": "The Witcher: Enhanced Edition", "en-US": "The Witcher: Enhanced Edition" },
        "summary": { "*": "Based on the novels by a popular Polish writer Andrzej Sapkowski." },
        "game": {
            "first_release_date": "2008-09-16T00:00:00+0000",
            "developers": [{ "name": "CD PROJEKT RED" }],
            "publishers": [{ "name": "Atari" }, { "name": "CD Projekt" }],
            "genres": [{ "name": { "*": "Role-playing (RPG)", "en-US": "Role-playing (RPG)" } }],
            "aggregated_rating": 85.5,
            "vertical_cover": {
                "url_format": "https://images.gog.com/7fbb815727527616881cb45a56f51a19e90ddf21ba00c9e22b4852d9bec6324a{formatter}.{ext}?namespace=gamesdb"
            },
            "background": {
                "url_format": "https://images.gog.com/fc1c44b2252e3200db66872630f7e21687bba217b6eabb188451556b5941cf63{formatter}.{ext}?namespace=gamesdb"
            },
            "logo": {
                "url_format": "https://images.gog.com/3a4d9190f3c0a0a8d63638193ef8c9af2ba58eb0b250295db2a28bccf852a76d{formatter}.{ext}?namespace=gamesdb"
            },
            "square_icon": {
                "url_format": "https://images.gog.com/1859d9ca7867f954e2629df725155f807810b7c27524b9382b42070b2727c066{formatter}.{ext}?namespace=gamesdb"
            },
            "screenshots": [
                {
                    "url_format": "https://images.gog.com/68e29ee730b820f4afc951b2569b6ff83f883ea873cf953f98e8fee89846b4a5{formatter}.{ext}?namespace=gamesdb"
                }
            ]
        }
    })
}

fn v2_json() -> Value {
    json!({
        "_links": {
            "boxArtImage": {
                "href": "https://images.gog-statics.com/32385c2c39b8715a9ccfb159ed481b55503b96526b00866f75a4af48461615a5.jpg"
            },
            "backgroundImage": {
                "href": "https://images.gog-statics.com/c73009d18e964448b9704ad9d69a7c68bab5f8a10df410254bb511f2f9198a3a.jpg"
            },
            "logo": {
                "href": "https://images.gog-statics.com/def9381ff2a8047fc343f023e3f976a65818f81381e616ac04094595cb1893a0.png"
            },
            "icon": {
                "href": "https://images.gog-statics.com/82ecfe17e7c3fa7fe3252664927ba9b0014ca17039d8ec1b46275677ab7a7898.png"
            }
        }
    })
}

fn product() -> GogProduct {
    serde_json::from_value(product_json()).expect("a valid product")
}

fn release() -> GamesDbRelease {
    serde_json::from_value(release_json()).expect("a valid release")
}

fn v2() -> GogV2Game {
    serde_json::from_value(v2_json()).expect("a valid v2 record")
}

/// The game with `overrides` laid over it (null: the field is removed, as `undefined`).
fn game(overrides: Value) -> Game {
    let mut value = json!({
        "id": "gog:1207658924",
        "source": "gog",
        "externalId": "1207658924",
        "platformId": "gog",
        "title": "The Witcher: Enhanced Edition",
        "sortTitle": "witcher enhanced edition",
        "installed": true,
        "launch": { "kind": "exec", "file": "C:\\Games\\witcher.exe", "args": [] },
        "tracking": { "mode": "spawned" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-10-29T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": { "gogProductId": "1207658924" }
    });
    if let (Some(base), Value::Object(overrides)) = (value.as_object_mut(), overrides) {
        for (key, entry) in overrides {
            if entry.is_null() {
                base.shift_remove(&key);
            } else {
                base.insert(key, entry);
            }
        }
    }
    serde_json::from_value(value).expect("a valid game")
}

fn candidate(external_id: &str, title: &str) -> MetadataCandidate {
    MetadataCandidate {
        scraper: ScraperId::Gog,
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

/// The module's response caches are the process's own: the tests that use them run one at a time.
static CACHES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Fresh {
    _serial: tokio::sync::MutexGuard<'static, ()>,
}

impl Drop for Fresh {
    fn drop(&mut self) {
        set_fetch_for_tests(None);
    }
}

/// beforeEach (`clearGogCaches`) and, when dropped, afterEach (`vi.unstubAllGlobals`).
async fn fresh() -> Fresh {
    let serial = CACHES.lock().await;
    clear_gog_caches();
    Fresh { _serial: serial }
}

fn answer(status: u16, body: impl Into<Vec<u8>>) -> FetchResponse {
    FetchResponse {
        status,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: body.into(),
        ..FetchResponse::default()
    }
}

fn not_found() -> FetchResponse {
    answer(404, r#"{"error":"not_found"}"#)
}

fn stub_with(route: impl Fn(&str) -> FetchResponse + Send + Sync + 'static) {
    set_fetch_for_tests(Some(Arc::new(move |request: FetchRequest| {
        let response = route(&request.url);
        async move { Ok(response) }.boxed()
    })));
}

/// Routes by URL prefix, everything else a 404; the URLs asked for are recorded.
fn stub_fetch(routes: Vec<(&'static str, Value)>) -> Arc<Mutex<Vec<String>>> {
    let urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = urls.clone();
    stub_with(move |url| {
        recorded.lock().push(url.to_string());
        match routes.iter().find(|(prefix, _)| url.starts_with(prefix)) {
            None => not_found(),
            Some((_, body)) => answer(200, body.to_string()),
        }
    });
    urls
}

const PRODUCTS_URL: &str = "https://api.gog.com/products/1207658924?expand=description,screenshots";
const GAMESDB_URL: &str = "https://gamesdb.gog.com/platforms/gog/external_releases/1207658924";
const V2_URL: &str = "https://api.gog.com/v2/games/1207658924?locale=en-US";

fn some(text: &str) -> Option<String> {
    Some(text.to_string())
}

fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

// --- helpers ---

#[test]
fn finds_the_product_id_and_formats_dates_and_image_templates() {
    assert_eq!(gog_product_id_of(&game(json!({}))), some("1207658924"));
    assert_eq!(
        gog_product_id_of(&game(json!({ "extra": null }))),
        some("1207658924")
    );
    assert_eq!(
        gog_product_id_of(&game(json!({ "extra": { "gogProductId": 1454587428 } }))),
        some("1454587428")
    );
    assert_eq!(
        gog_product_id_of(&game(
            json!({ "source": "steam", "externalId": "620", "extra": null })
        )),
        None
    );
    assert_eq!(
        gog_product_id_of(&game(
            json!({ "source": "gog", "externalId": "not-a-number", "extra": null })
        )),
        None
    );
    assert_eq!(
        gog_date_part(Some("2011-05-09T23:00:00+0200")),
        some("2011-05-09")
    );
    assert_eq!(
        gog_date_part(Some("2007-10-26T00:00:00+02:00")),
        some("2007-10-26")
    );
    assert_eq!(gog_date_part(Some("2014.11.27")), some("2014-11-27"));
    assert_eq!(gog_date_part(None), None);
    assert_eq!(gog_date_part(Some("soon")), None);
    let logo = release().game.and_then(|g| g.logo);
    assert_eq!(
        games_db_image_url(logo.as_ref(), "_glx_logo_2x", GamesDbImageExt::Png),
        some("https://images.gog.com/3a4d9190f3c0a0a8d63638193ef8c9af2ba58eb0b250295db2a28bccf852a76d_glx_logo_2x.png?namespace=gamesdb")
    );
    let plain = GamesDbImage {
        url_format: some("https://x/y.jpg"),
    };
    assert_eq!(
        games_db_image_url(Some(&plain), "", GamesDbImageExt::Jpg),
        None
    );
    assert_eq!(games_db_image_url(None, "", GamesDbImageExt::Jpg), None);
}

// --- mapGogProduct ---

#[test]
fn combines_the_product_record_with_the_gamesdb_release() {
    let result = map_gog_product(&product(), Some(&release()), None);
    assert_eq!(result.title, some("The Witcher: Enhanced Edition"));
    // Two <br>s in a row are a paragraph break, as in the Steam store text.
    assert_eq!(
        result.metadata.description,
        some("The Witcher is a role-playing game set in a dark fantasy world where moral ambiguity reigns.\n\nBecome The Witcher, Geralt of Rivia.\n\n\u{2022} Over 80 hours of gameplay")
    );
    assert_eq!(
        result.metadata.short_description,
        some("The Witcher is a role-playing game set in a dark fantasy world where moral ambiguity reigns.\n\nBecome The Witcher, Geralt of Rivia.")
    );
    assert_eq!(result.metadata.release_date, some("2007-10-26"));
    assert_eq!(
        result.metadata.developers,
        Some(strings(&["CD PROJEKT RED"]))
    );
    assert_eq!(
        result.metadata.publishers,
        Some(strings(&["Atari", "CD Projekt"]))
    );
    assert_eq!(
        result.metadata.genres,
        Some(strings(&["Role-playing (RPG)"]))
    );
    assert_eq!(result.metadata.rating, Some(85.5));
    assert_eq!(
        result.metadata.links,
        Some(GameMetadataLinks {
            store: some("https://www.gog.com/game/the_witcher"),
            website: None,
        })
    );
    assert_eq!(
        serde_json::to_value(&result.metadata.sources).expect("serializable"),
        json!({ "gog": "1207658924" })
    );
    let media = &result.media;
    assert_eq!(media.cover, some("https://images.gog.com/7fbb815727527616881cb45a56f51a19e90ddf21ba00c9e22b4852d9bec6324a.jpg?namespace=gamesdb"));
    assert_eq!(media.hero, some("https://images.gog.com/fc1c44b2252e3200db66872630f7e21687bba217b6eabb188451556b5941cf63_1600.jpg?namespace=gamesdb"));
    assert_eq!(media.logo, some("https://images.gog.com/3a4d9190f3c0a0a8d63638193ef8c9af2ba58eb0b250295db2a28bccf852a76d_glx_logo_2x.png?namespace=gamesdb"));
    assert_eq!(media.icon, some("https://images.gog.com/1859d9ca7867f954e2629df725155f807810b7c27524b9382b42070b2727c066_glx_square_icon_v2.png?namespace=gamesdb"));
    assert_eq!(
        media.screenshots,
        Some(strings(&["https://images.gog.com/68e29ee730b820f4afc951b2569b6ff83f883ea873cf953f98e8fee89846b4a5_1600.jpg?namespace=gamesdb"]))
    );
    assert_eq!(media.video, None);
}

#[test]
fn falls_back_to_the_product_images_and_the_v2_box_art_without_gamesdb() {
    let plain = map_gog_product(&product(), None, None);
    assert_eq!(plain.metadata.release_date, some("2011-05-09"));
    assert_eq!(plain.metadata.developers, Some(Vec::new()));
    assert_eq!(plain.metadata.rating, None);
    assert_eq!(plain.media.cover, None);
    assert_eq!(plain.media.hero, some("https://images-2.gog-statics.com/c73009d18e964448b9704ad9d69a7c68bab5f8a10df410254bb511f2f9198a3a.jpg"));
    assert_eq!(plain.media.logo, some("https://images-2.gog-statics.com/37d4a208d1f5bb0e163da540ac894ba46a7d566ede31aaaefc74bbcd46ebd190_glx_logo_2x.jpg"));
    assert_eq!(plain.media.icon, some("https://images-4.gog-statics.com/82ecfe17e7c3fa7fe3252664927ba9b0014ca17039d8ec1b46275677ab7a7898.png"));
    assert_eq!(
        plain.media.screenshots,
        Some(strings(&[
            "https://images-3.gog-statics.com/84aa9ca13d2dbbaaf9208d54690b015ec15643c021ada3f3d66f080ab2430047_ggvgl_2x.jpg",
            "https://images-2.gog-statics.com/second_ggvgl_2x.png",
        ]))
    );

    let with_v2 = map_gog_product(&product(), None, Some(&v2()));
    assert_eq!(with_v2.media.cover, some("https://images.gog-statics.com/32385c2c39b8715a9ccfb159ed481b55503b96526b00866f75a4af48461615a5.jpg"));
    assert_eq!(with_v2.media.logo, some("https://images.gog-statics.com/def9381ff2a8047fc343f023e3f976a65818f81381e616ac04094595cb1893a0.png"));

    let bare = GogProduct {
        id: 1,
        title: some("Bare"),
        ..GogProduct::default()
    };
    let bare = map_gog_product(&bare, None, None);
    assert_eq!(bare.metadata.description, None);
    assert_eq!(bare.metadata.links, Some(GameMetadataLinks::default()));
    assert_eq!(bare.media.screenshots, Some(Vec::new()));
}

/// Not in the original suite: there the parsed JSON was used as it is, so this came for free.
#[test]
fn leaves_out_the_empty_entries_of_a_record_not_the_lists_and_texts_they_are_in() {
    let release: GamesDbRelease = serde_json::from_value(json!({
        "title": { "en-US": null, "*": "Any Title", "de-DE": "Titel" },
        "summary": { "de-DE": null, "en-US": "A summary." },
        "game": {
            "developers": [null, { "name": null }, { "name": "CD PROJEKT RED" }],
            "genres": [{ "name": { "*": "RPG", "fr-FR": null } }]
        }
    }))
    .expect("a usable release");
    let product: GogProduct = serde_json::from_value(json!({
        "id": 1,
        "screenshots": [{
            "formatter_template_url": "https://x/a_{formatter}.png",
            "formatted_images": [
                { "formatter_name": "ggvgt" },
                { "formatter_name": "ggvgl_2x", "image_url": "https://x/a.jpg" }
            ]
        }]
    }))
    .expect("a usable product");
    let result = map_gog_product(&product, Some(&release), None);
    assert_eq!(result.title, some("Any Title"));
    assert_eq!(result.metadata.description, some("A summary."));
    assert_eq!(
        result.metadata.developers,
        Some(strings(&["CD PROJEKT RED"]))
    );
    assert_eq!(result.metadata.genres, Some(strings(&["RPG"])));
    assert_eq!(
        result.media.screenshots,
        Some(strings(&["https://x/a.jpg"]))
    );
}

// --- gogScraper ---

#[tokio::test]
async fn resolves_installed_gog_games_by_product_id_and_caches_the_responses() {
    let _fresh = fresh().await;
    let settings = default_settings();
    let urls = stub_fetch(vec![
        (PRODUCTS_URL, product_json()),
        (GAMESDB_URL, release_json()),
    ]);
    let candidates = GOG_SCRAPER
        .search(&game(json!({})), &settings, None)
        .await
        .expect("an answer");
    assert_eq!(
        candidates,
        vec![MetadataCandidate {
            by_id: Some(true),
            release_date: some("2007-10-26"),
            platform: some("PC"),
            cover: some("https://images.gog.com/7fbb815727527616881cb45a56f51a19e90ddf21ba00c9e22b4852d9bec6324a_glx_vertical_cover.jpg?namespace=gamesdb"),
            ..candidate("1207658924", "The Witcher: Enhanced Edition")
        }]
    );
    let result = GOG_SCRAPER
        .fetch(&game(json!({})), &candidates[0], &settings, None)
        .await
        .expect("an answer");
    assert_eq!(
        result.metadata.developers,
        Some(strings(&["CD PROJEKT RED"]))
    );
    let cover = result.media.cover.expect("a cover");
    assert!(cover.contains("7fbb8157") && cover.ends_with(".jpg?namespace=gamesdb"));
    assert_eq!(*urls.lock(), strings(&[PRODUCTS_URL, GAMESDB_URL]));
    assert_eq!(
        GOG_SCRAPER
            .search(
                &game(json!({ "source": "epic", "externalId": "x", "extra": null })),
                &settings,
                None
            )
            .await
            .expect("an answer"),
        Vec::new()
    );
}

#[tokio::test]
async fn uses_the_v2_record_for_box_art_when_gamesdb_is_unavailable() {
    let _fresh = fresh().await;
    let urls = stub_fetch(vec![(PRODUCTS_URL, product_json()), (V2_URL, v2_json())]);
    let result = GOG_SCRAPER
        .fetch(
            &game(json!({})),
            &candidate("1207658924", "x"),
            &default_settings(),
            None,
        )
        .await
        .expect("an answer");
    assert_eq!(result.media.cover, some("https://images.gog-statics.com/32385c2c39b8715a9ccfb159ed481b55503b96526b00866f75a4af48461615a5.jpg"));
    assert_eq!(result.metadata.release_date, some("2011-05-09"));
    assert_eq!(*urls.lock(), strings(&[PRODUCTS_URL, GAMESDB_URL, V2_URL]));
}

#[tokio::test]
async fn remembers_a_gamesdb_404_for_a_day_but_not_a_transient_failure() {
    let _fresh = fresh().await;
    let settings = default_settings();
    let witcher = game(json!({}));
    let asked = candidate("1207658924", "x");
    let gamesdb_calls = Arc::new(Mutex::new(0));
    let counted = gamesdb_calls.clone();
    stub_with(move |url| {
        if url.starts_with(PRODUCTS_URL) {
            return answer(200, product_json().to_string());
        }
        if url.starts_with(GAMESDB_URL) {
            let mut calls = counted.lock();
            *calls += 1;
            // Down for the first scrape (initial attempt plus its one retry), back for the next one.
            return if *calls <= 2 {
                answer(503, "Service Unavailable")
            } else {
                answer(200, release_json().to_string())
            };
        }
        not_found()
    });
    let first = GOG_SCRAPER
        .fetch(&witcher, &asked, &settings, None)
        .await
        .expect("an answer");
    assert_eq!(first.metadata.developers, Some(Vec::new()));
    assert_eq!(first.media.cover, None);
    assert_eq!(*gamesdb_calls.lock(), 2);
    // The outage must not be cached as "no data": the next scrape (or a forced refresh) asks gamesdb again.
    let second = GOG_SCRAPER
        .fetch(&witcher, &asked, &settings, None)
        .await
        .expect("an answer");
    assert_eq!(
        second.metadata.developers,
        Some(strings(&["CD PROJEKT RED"]))
    );
    assert!(second
        .media
        .cover
        .is_some_and(|cover| cover.ends_with("namespace=gamesdb")));
    assert_eq!(*gamesdb_calls.lock(), 3);

    // A genuine 404 is remembered: the second fetch does not ask gamesdb again.
    clear_gog_caches();
    let urls = stub_fetch(vec![(PRODUCTS_URL, product_json()), (V2_URL, v2_json())]);
    for _ in 0..2 {
        GOG_SCRAPER
            .fetch(&witcher, &asked, &settings, None)
            .await
            .expect("an answer");
    }
    let asked_gamesdb = urls
        .lock()
        .iter()
        .filter(|u| u.starts_with(GAMESDB_URL))
        .count();
    assert_eq!(asked_gamesdb, 1);
}

#[tokio::test]
async fn reports_unknown_products_and_rejects_bad_ids() {
    let _fresh = fresh().await;
    let settings = default_settings();
    stub_fetch(Vec::new());
    assert_eq!(
        GOG_SCRAPER
            .search(&game(json!({})), &settings, None)
            .await
            .expect("an answer"),
        Vec::new()
    );
    let unknown = GOG_SCRAPER
        .fetch(
            &game(json!({})),
            &candidate("1207658924", "x"),
            &settings,
            None,
        )
        .await
        .err()
        .expect("an unknown product fails");
    assert!(unknown.to_string().contains("no product 1207658924"));
    let bad = GOG_SCRAPER
        .fetch(&game(json!({})), &candidate("abc", "x"), &settings, None)
        .await
        .err()
        .expect("a bad id fails");
    assert!(bad.to_string().contains("Invalid GOG product id"));
}

#[tokio::test]
async fn searches_the_public_catalog_for_free_text_queries() {
    let _fresh = fresh().await;
    let urls = stub_fetch(vec![(
        "https://catalog.gog.com/v1/catalog?limit=8&query=like:witcher",
        json!({
            "products": [
                {
                    "id": "1207666883",
                    "title": "The Witcher Adventure Game",
                    "releaseDate": "2014.11.27",
                    "coverVertical": "https://images.gog-statics.com/28a3e31f.jpg",
                    "productType": "game"
                },
                {
                    "id": "1207658924",
                    "title": "The Witcher: Enhanced Edition",
                    "releaseDate": "2008.09.16",
                    "coverVertical": "https://images.gog-statics.com/cover.jpg",
                    "productType": "game"
                },
                { "id": "bogus", "title": "skipped" }
            ]
        }),
    )]);
    let candidates = GOG_SCRAPER
        .search(
            &game(json!({ "source": "manual", "externalId": "C:\\x.exe", "extra": null })),
            &default_settings(),
            Some("witcher"),
        )
        .await
        .expect("an answer");
    assert_eq!(
        candidates,
        vec![
            MetadataCandidate {
                release_date: some("2014-11-27"),
                platform: some("PC"),
                cover: some("https://images.gog-statics.com/28a3e31f.jpg"),
                ..candidate("1207666883", "The Witcher Adventure Game")
            },
            MetadataCandidate {
                release_date: some("2008-09-16"),
                platform: some("PC"),
                cover: some("https://images.gog-statics.com/cover.jpg"),
                ..candidate("1207658924", "The Witcher: Enhanced Edition")
            },
        ]
    );
    assert_eq!(
        urls.lock()[0],
        "https://catalog.gog.com/v1/catalog?limit=8&query=like:witcher&order=desc:score&productType=in:game"
    );
}
