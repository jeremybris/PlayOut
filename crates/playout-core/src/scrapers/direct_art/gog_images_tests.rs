use playout_shared::types::ArtKind;
use serde_json::json;

use super::gog_images::{
    create_gog_images_source, games_db_keys_of, gog_formatted_url, GamesDbKey, GogImagesOptions,
    GogImagesSource,
};
use super::test_support::{answer, art_game, fake_game, fast_limiter, stub_fetch, test_settings};
use crate::logger::Logger;
use crate::scrapers::types::{ArtGame, ArtIds, ArtSourceId, DirectArtSource};

const GAMESDB: &str = "https://gamesdb.test";
const GOGAPI: &str = "https://api.test";
const HASH: &str = "https://images.gog.com/abc123def";

fn source() -> GogImagesSource {
    create_gog_images_source(GogImagesOptions {
        games_db_base_url: Some(GAMESDB.into()),
        gog_api_base_url: Some(GOGAPI.into()),
        limiter: Some(fast_limiter()),
        log: Some(Logger::silent()),
        ..Default::default()
    })
}

fn gog(id: &str) -> ArtIds {
    ArtIds {
        gog_product_id: Some(id.into()),
        ..Default::default()
    }
}

fn platforms(keys: &[GamesDbKey]) -> Vec<&'static str> {
    keys.iter().map(|k| k.platform.as_str()).collect()
}

#[test]
fn applies_a_formatter_to_a_stored_hash_and_to_a_url_format_template() {
    assert_eq!(
        gog_formatted_url(
            "//images-4.gog-statics.com/abc",
            "glx_vertical_cover",
            "jpg"
        )
        .as_deref(),
        Some("https://images-4.gog-statics.com/abc_glx_vertical_cover.jpg")
    );
    assert_eq!(
        gog_formatted_url(&format!("{HASH}_{{formatter}}.{{ext}}"), "1600", "jpg"),
        Some(format!("{HASH}_1600.jpg"))
    );
    // The form gamesdb really answers with: the formatter supplies the underscore.
    assert_eq!(
        gog_formatted_url(
            &format!("{HASH}{{formatter}}.{{ext}}?namespace=gamesdb"),
            "1600",
            "jpg"
        ),
        Some(format!("{HASH}_1600.jpg?namespace=gamesdb"))
    );
    assert_eq!(gog_formatted_url("not a url", "x", "jpg"), None);
}

#[test]
fn orders_the_gamesdb_keys_gog_origin_uplay_and_includes_steam_only_on_request() {
    let ids = ArtIds {
        gog_product_id: Some("1".into()),
        ea_offer_id: Some("OFB".into()),
        ubisoft_id: Some("77".into()),
        steam_app_id: Some(620),
        ..Default::default()
    };
    assert_eq!(
        platforms(&games_db_keys_of(&ids, None)),
        ["gog", "origin", "uplay"]
    );
    assert_eq!(
        platforms(&games_db_keys_of(&ids, true)),
        ["gog", "origin", "uplay", "steam"]
    );
}

#[tokio::test]
async fn uses_the_stored_image_hash_without_any_request() {
    let fetch = stub_fetch(vec![]);
    let found = source()
        .candidates(
            &[ArtGame {
                game: fake_game(
                    "gog",
                    "1",
                    json!({ "gogProductId": "1", "gogImage": "//images-4.gog-statics.com/abc" }),
                ),
                ids: gog("1"),
            }],
            &[ArtKind::Cover, ArtKind::Hero, ArtKind::Icon, ArtKind::Logo],
            &test_settings(),
        )
        .await
        .unwrap();
    let art = &found["gog:1"];
    let cover = &art[&ArtKind::Cover][0];
    assert_eq!(
        cover.url.as_deref(),
        Some("https://images-4.gog-statics.com/abc_glx_vertical_cover.jpg")
    );
    assert_eq!((cover.width, cover.height), (Some(342), Some(482)));
    assert_eq!(cover.source, ArtSourceId::GogImages);
    assert_eq!(
        art[&ArtKind::Hero][0].url.as_deref(),
        Some("https://images-4.gog-statics.com/abc_1600.jpg")
    );
    assert_eq!(
        art[&ArtKind::Icon][0].url.as_deref(),
        Some("https://images-4.gog-statics.com/abc_glx_square_icon_v2.jpg")
    );
    assert!(art.get(&ArtKind::Logo).is_none());
    assert!(fetch.calls().is_empty());
}

#[tokio::test]
async fn resolves_a_gog_product_through_one_gamesdb_json_and_skips_plain_steam_ids() {
    let format = format!("{HASH}_{{formatter}}.{{ext}}");
    let fetch = stub_fetch(vec![(
        format!("{GAMESDB}/platforms/gog/external_releases/1207658924"),
        answer(json!({
            "game": {
                "vertical_cover": { "url_format": format },
                "background": { "url_format": format }
            }
        })),
    )]);
    let found = source()
        .candidates(
            &[
                art_game("gog", "1207658924", gog("1207658924")),
                art_game(
                    "steam",
                    "620",
                    ArtIds {
                        steam_app_id: Some(620),
                        ..Default::default()
                    },
                ),
            ],
            &[ArtKind::Cover, ArtKind::Hero],
            &test_settings(),
        )
        .await
        .unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["gog:1207658924"]);
    let art = &found["gog:1207658924"];
    assert_eq!(
        art[&ArtKind::Cover][0].url,
        Some(format!("{HASH}_glx_vertical_cover.jpg"))
    );
    assert_eq!(art[&ArtKind::Hero][0].url, Some(format!("{HASH}_1600.jpg")));
    assert_eq!(fetch.calls().len(), 1);
}

#[tokio::test]
async fn resolves_ea_offers_through_the_origin_platform_and_falls_back_to_box_art_image_for_gog_ids(
) {
    let fetch = stub_fetch(vec![
        (
            format!("{GAMESDB}/platforms/origin/external_releases/OFB-EAST1000011"),
            answer(json!({
                "game": { "vertical_cover": { "url_format": format!("{HASH}_{{formatter}}.{{ext}}") } }
            })),
        ),
        (
            format!("{GOGAPI}/v2/games/42"),
            answer(json!({
                "_links": { "boxArtImage": { "href": "https://images.gog.com/box.jpg" } }
            })),
        ),
    ]);
    let found = source()
        .candidates(
            &[
                art_game(
                    "ea",
                    "OFB-EAST1000011",
                    ArtIds {
                        ea_offer_id: Some("OFB-EAST1000011".into()),
                        ..Default::default()
                    },
                ),
                art_game("gog", "42", gog("42")),
            ],
            &[ArtKind::Cover],
            &test_settings(),
        )
        .await
        .unwrap();
    assert_eq!(
        found["ea:OFB-EAST1000011"][&ArtKind::Cover][0].url,
        Some(format!("{HASH}_glx_vertical_cover.jpg"))
    );
    let cover = &found["gog:42"][&ArtKind::Cover][0];
    assert_eq!(cover.url.as_deref(), Some("https://images.gog.com/box.jpg"));
    assert_eq!(cover.width, Some(171));
    // origin: 1 request; gog 42: gamesdb 404 + v2 = 2 requests
    assert_eq!(fetch.calls().len(), 3);
}
