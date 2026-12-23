use playout_shared::types::ArtKind;

use super::steam_cdn::{create_steam_cdn_source, steam_cover_fallbacks};
use super::test_support::{art_game, test_settings};
use crate::scrapers::types::{ArtIds, ArtSourceId, DirectArtSource};

#[tokio::test]
async fn builds_the_2x_to_1x_cover_chain_hero_and_logo_urls_without_a_request() {
    let s = create_steam_cdn_source();
    assert_eq!(s.batch_size(), 1);
    assert!(s.is_configured(&test_settings()));
    let found = s
        .candidates(
            &[
                art_game(
                    "steam",
                    "620",
                    ArtIds {
                        steam_app_id: Some(620),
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
            &[ArtKind::Cover, ArtKind::Hero, ArtKind::Logo, ArtKind::Icon],
            &test_settings(),
        )
        .await
        .unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["steam:620"]);
    let art = &found["steam:620"];
    let cover = &art[&ArtKind::Cover];
    assert_eq!(
        cover
            .iter()
            .map(|c| c.url.as_deref().unwrap())
            .collect::<Vec<_>>(),
        [
            "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg",
            "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900.jpg"
        ]
    );
    assert_eq!(cover[1].width, Some(300));
    assert_eq!(cover[1].height, Some(450));
    assert_eq!(cover[1].source, ArtSourceId::SteamCdn);
    assert_eq!(
        art[&ArtKind::Hero][0].url.as_deref(),
        Some("https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_hero.jpg")
    );
    assert_eq!(
        art[&ArtKind::Logo][0].url.as_deref(),
        Some("https://cdn.cloudflare.steamstatic.com/steam/apps/620/logo.png")
    );
    assert!(art.get(&ArtKind::Icon).is_none());
}

#[test]
fn derives_the_small_cover_fallback_from_a_seed_url() {
    assert_eq!(
        steam_cover_fallbacks(
            "https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900_2x.jpg"
        ),
        ["https://cdn.cloudflare.steamstatic.com/steam/apps/620/library_600x900.jpg"]
    );
    assert!(steam_cover_fallbacks("https://example.com/cover.jpg").is_empty());
}
