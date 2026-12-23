use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use playout_shared::types::ArtKind;
use serde_json::{json, Value};

use super::epic_catalog::{
    create_epic_catalog_source, epic_candidates, index_catalog, parse_catcache, EpicCatalogItem,
    EpicCatalogOptions,
};
use super::test_support::{art_game, test_settings};
use crate::logger::Logger;
use crate::scrapers::types::{ArtIds, ArtSourceId, DirectArtSource};

fn items_json() -> Value {
    json!([
        {
            "id": "A1B2C3",
            "namespace": "ns1",
            "title": "Watch Dogs",
            "keyImages": [
                {
                    "type": "DieselGameBoxTall",
                    "url": "https://cdn1.epicgames.com/tall.jpg",
                    "width": 1200,
                    "height": 1600
                },
                {
                    "type": "DieselGameBox",
                    "url": "https://cdn1.epicgames.com/wide.jpg",
                    "width": 1920,
                    "height": 1080
                },
                {
                    "type": "DieselGameBoxLogo",
                    "url": "https://cdn1.epicgames.com/logo.png",
                    "width": 800,
                    "height": 400
                }
            ],
            "categories": [{ "path": "games" }],
            "releaseInfo": [{ "appId": "Jasper", "platform": ["Windows"] }]
        },
        {
            "id": "D4E5F6",
            "title": "Offer only",
            "keyImages": [{ "type": "OfferImageTall", "url": "https://cdn1.epicgames.com/offer.jpg" }],
            "releaseInfo": [{ "appId": "Albacore" }]
        },
        { "id": "NOIMG", "title": "No images", "keyImages": [] }
    ])
}

fn items() -> Vec<EpicCatalogItem> {
    serde_json::from_value(items_json()).unwrap()
}

#[test]
fn decodes_the_base64_json_array_and_a_plain_json_file_alike() {
    let text = items_json().to_string();
    assert_eq!(
        parse_catcache(STANDARD.encode(&text).as_bytes())
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        parse_catcache(format!("\u{feff}{text}").as_bytes())
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn indexes_by_catalog_item_id_and_app_name_skipping_items_without_images() {
    let index = index_catalog(&items());
    assert_eq!(index["a1b2c3"].title.as_deref(), Some("Watch Dogs"));
    assert_eq!(index["jasper"].title.as_deref(), Some("Watch Dogs"));
    assert!(!index.contains_key("noimg"));
}

#[test]
fn builds_the_resized_cover_hero_and_logo_urls() {
    let items = items();
    let art = epic_candidates(
        &items[0],
        &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
    );
    let cover = &art[&ArtKind::Cover][0];
    assert_eq!(
        cover.url.as_deref(),
        Some("https://cdn1.epicgames.com/tall.jpg?w=600&h=900&resize=1")
    );
    assert_eq!((cover.width, cover.height), (Some(675), Some(900)));
    assert_eq!(cover.source, ArtSourceId::EpicCatalog);
    let hero = &art[&ArtKind::Hero][0];
    assert_eq!(
        hero.url.as_deref(),
        Some("https://cdn1.epicgames.com/wide.jpg")
    );
    assert_eq!((hero.width, hero.height), (Some(1920), Some(1080)));
    let logo = &art[&ArtKind::Logo][0];
    assert_eq!(
        logo.url.as_deref(),
        Some("https://cdn1.epicgames.com/logo.png")
    );
    assert_eq!(logo.width, Some(800));
    assert!(art.get(&ArtKind::Icon).is_none());
    assert_eq!(
        epic_candidates(&items[1], &[ArtKind::Cover])[&ArtKind::Cover][0]
            .url
            .as_deref(),
        Some("https://cdn1.epicgames.com/offer.jpg?w=600&h=900&resize=1")
    );
}

fn app_name(name: &str) -> ArtIds {
    ArtIds {
        epic_app_name: Some(name.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn answers_from_catcache_bin_by_catalog_item_id_or_app_name_nothing_without_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("catcache.bin");
    std::fs::write(&file, STANDARD.encode(items_json().to_string())).unwrap();
    let s = create_epic_catalog_source(EpicCatalogOptions {
        catcache_file: Some(file),
        log: Some(Logger::silent()),
    });
    assert_eq!(s.batch_size(), 1);
    let found = s
        .candidates(
            &[
                art_game("epic", "Jasper", app_name("Jasper")),
                art_game(
                    "epic",
                    "x",
                    ArtIds {
                        epic_catalog_item_id: Some("d4e5f6".into()),
                        ..Default::default()
                    },
                ),
                art_game("epic", "unknown", app_name("unknown")),
                art_game(
                    "steam",
                    "1",
                    ArtIds {
                        steam_app_id: Some(1),
                        ..Default::default()
                    },
                ),
            ],
            &[ArtKind::Cover],
            &test_settings(),
        )
        .await
        .unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["epic:Jasper", "epic:x"]);
    let url = found["epic:Jasper"][&ArtKind::Cover][0].url.clone();
    assert!(url.unwrap().contains("tall.jpg"));

    let missing = create_epic_catalog_source(EpicCatalogOptions {
        catcache_file: Some(dir.path().join("none.bin")),
        log: Some(Logger::silent()),
    });
    assert!(missing
        .candidates(
            &[art_game("epic", "Jasper", app_name("Jasper"))],
            &[ArtKind::Cover],
            &test_settings(),
        )
        .await
        .unwrap()
        .is_empty());
}
