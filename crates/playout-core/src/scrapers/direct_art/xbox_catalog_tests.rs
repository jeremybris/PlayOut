use playout_shared::types::ArtKind;
use serde_json::{json, Value};

use super::test_support::{answer, art_game, fast_limiter, stub_fetch, test_settings};
use super::xbox_catalog::{
    create_xbox_catalog_source, xbox_candidates, XboxCatalogOptions, XboxCatalogSource,
};
use crate::logger::Logger;
use crate::scrapers::types::{ArtIds, ArtSourceId, DirectArtSource};

const BASE: &str = "https://catalog.test/v7.0";

fn product() -> Value {
    json!({
        "ProductId": "9NBLGGH4R315",
        "LocalizedProperties": [
            {
                "Images": [
                    {
                        "ImagePurpose": "Poster",
                        "Uri": "//store-images.s-microsoft.com/poster.jpg",
                        "Width": 1080,
                        "Height": 1620
                    },
                    { "ImagePurpose": "SuperHeroArt", "Uri": "https://store-images.s-microsoft.com/hero.jpg" },
                    {
                        "ImagePurpose": "Logo",
                        "Uri": "https://store-images.s-microsoft.com/logo.png",
                        "Width": 300,
                        "Height": 300
                    },
                    { "ImagePurpose": "Tile", "Uri": "https://store-images.s-microsoft.com/tile.png" }
                ]
            }
        ]
    })
}

fn source() -> XboxCatalogSource {
    create_xbox_catalog_source(XboxCatalogOptions {
        base_url: Some(BASE.into()),
        limiter: Some(fast_limiter()),
        log: Some(Logger::silent()),
        ..Default::default()
    })
}

fn store(id: &str) -> ArtIds {
    ArtIds {
        xbox_store_id: Some(id.into()),
        ..Default::default()
    }
}

#[test]
fn picks_the_poster_at_600x900_and_the_hero_logo_tile() {
    let art = xbox_candidates(
        &product(),
        &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
    );
    let cover = &art[&ArtKind::Cover][0];
    assert_eq!(
        cover.url.as_deref(),
        Some("https://store-images.s-microsoft.com/poster.jpg?w=600&h=900&mode=scale&q=90")
    );
    assert_eq!((cover.width, cover.height), (Some(600), Some(900)));
    assert_eq!(cover.source, ArtSourceId::XboxCatalog);
    let url = |kind: ArtKind| art[&kind][0].url.clone().unwrap();
    assert!(url(ArtKind::Hero).contains("hero.jpg?w=1920"));
    assert_eq!(
        url(ArtKind::Logo),
        "https://store-images.s-microsoft.com/logo.png"
    );
    assert_eq!(art[&ArtKind::Logo][0].width, Some(300));
    assert!(url(ArtKind::Icon).contains("tile.png?w=256"));
}

#[tokio::test]
async fn asks_the_display_catalog_once_per_batch_and_maps_products_back_to_games() {
    let fetch = stub_fetch(vec![(
        format!("{BASE}/products"),
        answer(json!({ "Products": [product()] })),
    )]);
    let s = source();
    assert_eq!(s.batch_size(), 20);
    let found = s
        .candidates(
            &[
                art_game("xbox", "a", store("9nblggh4r315")),
                art_game("xbox", "b", store("9PGZ8XXXXXXX")),
                art_game(
                    "xbox",
                    "c",
                    ArtIds {
                        xbox_title_id: Some("123".into()),
                        ..Default::default()
                    },
                ),
                art_game("xbox", "d", store("bad id!")),
            ],
            &[ArtKind::Cover],
            &test_settings(),
        )
        .await
        .unwrap();
    let calls = fetch.calls();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].contains("bigIds=9NBLGGH4R315,9PGZ8XXXXXXX&market=US&languages=en-US"),
        "{}",
        calls[0]
    );
    assert_eq!(found.keys().collect::<Vec<_>>(), ["xbox:a"]);
    assert_eq!(found["xbox:a"][&ArtKind::Cover][0].width, Some(600));
}

#[tokio::test]
async fn makes_no_request_without_store_ids_and_survives_an_error_response() {
    let fetch = stub_fetch(vec![(
        format!("{BASE}/products"),
        Box::new(|_| (400, json!("nope"))),
    )]);
    let s = source();
    let steam = ArtIds {
        steam_app_id: Some(1),
        ..Default::default()
    };
    assert!(s
        .candidates(
            &[art_game("steam", "1", steam)],
            &[ArtKind::Cover],
            &test_settings()
        )
        .await
        .unwrap()
        .is_empty());
    assert!(fetch.calls().is_empty());
    assert!(s
        .candidates(
            &[art_game("xbox", "a", store("9NBLGGH4R315"))],
            &[ArtKind::Cover],
            &test_settings()
        )
        .await
        .unwrap()
        .is_empty());
}
