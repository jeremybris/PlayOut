use playout_shared::types::ArtKind;
use serde_json::{json, Value};

use super::steamgriddb_platform::{
    create_steam_grid_db_platform_source, sgdb_keys_of, split_response, SgdbImage,
    SteamGridDbPlatformOptions, SteamGridDbPlatformSource,
};
use super::test_support::{answer, art_game, fast_limiter, stub_fetch, test_settings};
use crate::logger::Logger;
use crate::scrapers::types::{ArtIds, ArtSourceId, DirectArtSource};

const BASE: &str = "https://sgdb.test/api/v2";

fn grid(id: i64, score: i64, extra: Value) -> Value {
    let mut image = json!({
        "id": id,
        "score": score,
        "url": format!("https://cdn2.steamgriddb.com/grid/{id}.png"),
        "width": 600,
        "height": 900,
        "nsfw": false,
        "humor": false
    });
    for (key, value) in extra.as_object().into_iter().flatten() {
        image[key.as_str()] = value.clone();
    }
    image
}

fn image(value: Value) -> SgdbImage {
    serde_json::from_value(value).unwrap()
}

fn source() -> SteamGridDbPlatformSource {
    create_steam_grid_db_platform_source(SteamGridDbPlatformOptions {
        base_url: Some(BASE.into()),
        limiter: Some(fast_limiter()),
        log: Some(Logger::silent()),
    })
}

fn steam(app_id: i64) -> ArtIds {
    ArtIds {
        steam_app_id: Some(app_id),
        ..Default::default()
    }
}

#[test]
fn maps_ids_to_steamgriddb_platforms() {
    let keys = sgdb_keys_of(&ArtIds {
        steam_app_id: Some(620),
        epic_app_name: Some("Jasper".into()),
        ea_offer_id: Some("OFB".into()),
        battlenet_code: Some("wow".into()),
        ubisoft_id: Some("7".into()),
        ..Default::default()
    });
    assert_eq!(
        keys.iter()
            .map(|k| (k.platform.as_str(), k.id.as_str()))
            .collect::<Vec<_>>(),
        [
            ("steam", "620"),
            ("egs", "Jasper"),
            ("origin", "OFB"),
            ("bnet", "wow"),
            ("uplay", "7")
        ]
    );
}

#[test]
fn handles_the_single_id_and_the_multi_id_response_shapes() {
    let one = grid(1, 5, json!({}));
    assert_eq!(
        split_response(&json!({ "success": true, "data": [one] }), 1),
        [vec![image(one.clone())]]
    );
    assert_eq!(
        split_response(
            &json!({
                "success": true,
                "data": [{ "success": true, "data": [one] }, { "success": false }]
            }),
            2
        ),
        [vec![image(one)], vec![]]
    );
}

#[tokio::test]
async fn needs_an_api_key() {
    let fetch = stub_fetch(vec![]);
    let s = source();
    assert!(!s.is_configured(&test_settings()));
    assert!(s
        .candidates(
            &[art_game("steam", "620", steam(620))],
            &[ArtKind::Cover],
            &test_settings()
        )
        .await
        .unwrap()
        .is_empty());
    assert!(fetch.calls().is_empty());
}

#[tokio::test]
async fn asks_one_grids_request_per_platform_batch_and_keeps_the_top_voted_static_grid() {
    let fetch = stub_fetch(vec![
        (
            format!("{BASE}/grids/steam/620,440"),
            answer(json!({
                "success": true,
                "data": [
                    {
                        "success": true,
                        "data": [
                            grid(1, 3, json!({})),
                            grid(2, 9, json!({ "humor": true })),
                            grid(3, 7, json!({}))
                        ]
                    },
                    { "success": false, "errors": ["Game not found"] }
                ]
            })),
        ),
        (
            format!("{BASE}/grids/egs/Jasper"),
            answer(json!({ "success": true, "data": [grid(4, 1, json!({}))] })),
        ),
    ]);
    let mut settings = test_settings();
    settings.scrapers.steamgriddb.api_key = "k".into();
    let s = source();
    assert!(s.is_configured(&settings));
    assert_eq!(s.batch_size(), 50);
    let found = s
        .candidates(
            &[
                art_game("steam", "620", steam(620)),
                art_game("steam", "440", steam(440)),
                art_game(
                    "epic",
                    "Jasper",
                    ArtIds {
                        epic_app_name: Some("Jasper".into()),
                        ..Default::default()
                    },
                ),
                art_game(
                    "gog",
                    "1",
                    ArtIds {
                        gog_product_id: Some("1".into()),
                        ..Default::default()
                    },
                ),
            ],
            &[ArtKind::Cover],
            &settings,
        )
        .await
        .unwrap();
    let calls = fetch.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls[0].contains(
            "/grids/steam/620,440?dimensions=600x900&types=static&nsfw=false&humor=false&epilepsy=false"
        ),
        "{}",
        calls[0]
    );
    let mut keys: Vec<&String> = found.keys().collect();
    keys.sort();
    assert_eq!(keys, ["epic:Jasper", "steam:620"]);
    let cover = &found["steam:620"][&ArtKind::Cover][0];
    assert_eq!(
        cover.url.as_deref(),
        Some("https://cdn2.steamgriddb.com/grid/3.png")
    );
    assert_eq!((cover.width, cover.height), (Some(600), Some(900)));
    assert_eq!(cover.source, ArtSourceId::SteamgriddbPlatform);
}

#[tokio::test]
async fn uses_the_heroes_logos_icons_endpoints_for_the_other_kinds() {
    let fetch = stub_fetch(vec![
        (
            format!("{BASE}/heroes/steam/620"),
            answer(json!({
                "success": true,
                "data": [grid(5, 1, json!({ "width": 1920, "height": 620 }))]
            })),
        ),
        (
            format!("{BASE}/logos/steam/620"),
            answer(json!({ "success": true, "data": [] })),
        ),
        (
            format!("{BASE}/icons/steam/620"),
            answer(json!({
                "success": true,
                "data": [grid(6, 1, json!({ "width": 64, "height": 64 }))]
            })),
        ),
    ]);
    let mut settings = test_settings();
    settings.scrapers.steamgriddb.api_key = "k".into();
    let found = source()
        .candidates(
            &[art_game("steam", "620", steam(620))],
            &[ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
            &settings,
        )
        .await
        .unwrap();
    let calls = fetch.calls();
    assert_eq!(
        calls
            .iter()
            .map(|c| url::Url::parse(c).unwrap().path().to_string())
            .collect::<Vec<_>>(),
        [
            "/api/v2/heroes/steam/620",
            "/api/v2/logos/steam/620",
            "/api/v2/icons/steam/620"
        ]
    );
    assert!(calls[0].contains("dimensions=1920x620%2C3840x1240"));
    let art = &found["steam:620"];
    assert_eq!(art[&ArtKind::Hero][0].width, Some(1920));
    assert!(art.get(&ArtKind::Logo).is_none());
    assert_eq!(art[&ArtKind::Icon][0].width, Some(64));
}
