// Port of src/main/scrapers/gog-api.live.test.ts: live checks against GOG's keyless endpoints
// (docs/research/metadata-apis.md §7). They only run when PLAYOUT_LIVE=1 is set, so the normal suite never touches the
// network; every call is bounded by its own timeout.

use std::future::Future;
use std::time::Duration;

use playout_shared::defaults::default_settings;
use playout_shared::types::{Game, ScraperId};
use serde_json::json;

use super::gog_api::{load_games_db_release, load_gog_product, GOG_SCRAPER};

/// The Witcher: Enhanced Edition, the product the research report verified.
const WITCHER: &str = "1207658924";

/// `describe.skipIf(!live)`.
fn live() -> bool {
    let live = std::env::var("PLAYOUT_LIVE").is_ok_and(|value| value == "1");
    if !live {
        eprintln!("skipped: PLAYOUT_LIVE is not 1");
    }
    live
}

async fn within<T>(seconds: u64, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(seconds), work)
        .await
        .expect("the live check took too long")
}

fn game() -> Game {
    serde_json::from_value(json!({
        "id": format!("gog:{WITCHER}"),
        "source": "gog",
        "externalId": WITCHER,
        "platformId": "gog",
        "title": "The Witcher",
        "sortTitle": "witcher",
        "installed": true,
        "launch": { "kind": "uri", "uri": format!("goggalaxy://openGameView/{WITCHER}") },
        "tracking": { "mode": "none" },
        "hidden": false,
        "favorite": false,
        "playtimeMinutes": 0,
        "playCount": 0,
        "addedAt": "2026-10-29T00:00:00.000Z",
        "metadata": {},
        "media": {},
        "metadataStatus": "none",
        "user": {},
        "extra": { "gogProductId": WITCHER }
    }))
    .expect("a valid game")
}

fn names_witcher(title: Option<&str>) -> bool {
    title.is_some_and(|title| title.to_lowercase().contains("witcher"))
}

#[tokio::test]
async fn reads_the_product_and_the_gamesdb_release() {
    if !live() {
        return;
    }
    within(30, async {
        let product = load_gog_product(WITCHER).await.expect("GOG answers");
        assert!(names_witcher(product.and_then(|p| p.title).as_deref()));
        let release = load_games_db_release(WITCHER).await;
        let format = release
            .and_then(|r| r.game)
            .and_then(|g| g.vertical_cover)
            .and_then(|c| c.url_format)
            .expect("a cover template");
        assert!(format.contains("{formatter}"));
        assert_eq!(
            load_gog_product("999999999999").await.expect("GOG answers"),
            None
        );
    })
    .await;
}

#[tokio::test]
async fn scrapes_the_game_end_to_end_with_text_and_art_urls() {
    if !live() {
        return;
    }
    within(45, async {
        let settings = default_settings();
        let candidates = GOG_SCRAPER
            .search(&game(), &settings, None)
            .await
            .expect("GOG answers");
        assert_eq!(candidates.len(), 1);
        let result = GOG_SCRAPER
            .fetch(&game(), &candidates[0], &settings, None)
            .await
            .expect("GOG answers");
        assert!(names_witcher(result.title.as_deref()));
        let description = result.metadata.description.unwrap_or_default();
        assert!(description.encode_utf16().count() > 50);
        let date = result.metadata.release_date.unwrap_or_default();
        assert!(chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d").is_ok() && date.len() == 10);
        let cover = result.media.cover.unwrap_or_default();
        assert!(cover.starts_with("https://"));
        assert!(result.media.hero.is_some_and(|u| u.starts_with("https://")));
        assert!(result.media.logo.is_some_and(|u| u.starts_with("https://")));
        let head = reqwest::Client::new()
            .head(&cover)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .expect("the cover's host answers");
        assert!(head.status().is_success());
    })
    .await;
}

#[tokio::test]
async fn searches_the_public_catalog() {
    if !live() {
        return;
    }
    within(30, async {
        let candidates = GOG_SCRAPER
            .search(&game(), &default_settings(), Some("witcher"))
            .await
            .expect("GOG answers");
        assert!(!candidates.is_empty());
        assert!(candidates.len() <= 8);
        assert_eq!(candidates[0].scraper, ScraperId::Gog);
        assert!(candidates.iter().all(|c| !c.external_id.is_empty()
            && c.external_id.chars().all(|digit| digit.is_ascii_digit())));
    })
    .await;
}
