// Port of src/main/scrapers/local-art/galaxy-cache.test.ts.
use std::path::Path;

use playout_shared::types::{ArtKind, SourceId};

use super::galaxy_cache::{
    create_galaxy_cache_source, galaxy_keys_of, GalaxyCacheOptions, GalaxyCacheSource, GalaxyKey,
    GalaxyPlatform,
};
use super::test_support::{assert_path, assert_size, game, settings, temp_dir, write_tree};
use crate::logger::Logger;
use crate::scrapers::test_helpers::webp_bytes;
use crate::scrapers::types::{ArtIds, ArtSourceId, LocalArtSource};

fn sha() -> String {
    "f".repeat(64)
}

fn fixture(dir: &Path) {
    let sha = sha();
    let cover = || webp_bytes(342, 482, None);
    write_tree(
        dir,
        [
            (
                format!("123456/steam/440/{sha}_glx_vertical_cover.webp"),
                cover(),
            ),
            (
                format!("123456/steam/440/{sha}_glx_bg_top_padding_7.webp"),
                webp_bytes(1600, 650, None),
            ),
            (
                format!("123456/steam/440/{sha}_glx_square_icon_v2.webp"),
                webp_bytes(112, 112, None),
            ),
            (
                format!("123456/epic/Jasper/{sha}_glx_vertical_cover.webp"),
                webp_bytes(342, 482, Some(true)),
            ),
            (
                format!("123456/origin/OFB-EAST1000011/{sha}_glx_vertical_cover.webp"),
                cover(),
            ),
            (
                format!("123456/xboxone/1015340672/{sha}_glx_vertical_cover.webp"),
                cover(),
            ),
            (
                format!("123456/battlenet/wow/{sha}_glx_vertical_cover.webp"),
                cover(),
            ),
            (
                format!("123456/gog/1207659039/{sha}_glx_vertical_cover.webp"),
                webp_bytes(460, 215, None),
            ),
            ("common/Cache/data_0".to_string(), b"chromium".to_vec()),
            ("1-overlay/Cache/data_0".to_string(), b"chromium".to_vec()),
        ],
    );
}

fn source(dir: &Path) -> GalaxyCacheSource {
    create_galaxy_cache_source(Some(GalaxyCacheOptions {
        webcache_dir: Some(dir.to_path_buf()),
        log: Some(Logger::silent()),
    }))
}

#[test]
fn maps_every_id_space_to_its_platform_folder_and_keeps_only_numeric_xbox_ids() {
    let keys = galaxy_keys_of(&ArtIds {
        steam_app_id: Some(440),
        epic_app_name: Some("Jasper".into()),
        gog_product_id: Some("1207659039".into()),
        ea_offer_id: Some("OFB-EAST1000011".into()),
        xbox_store_id: Some("9NBLGGH4R315".into()),
        xbox_title_id: Some("1015340672".into()),
        battlenet_code: Some("wow".into()),
        ..Default::default()
    });
    let expected = [
        (GalaxyPlatform::Steam, "440"),
        (GalaxyPlatform::Epic, "Jasper"),
        (GalaxyPlatform::Gog, "1207659039"),
        (GalaxyPlatform::Origin, "OFB-EAST1000011"),
        (GalaxyPlatform::Xboxone, "1015340672"),
        (GalaxyPlatform::Battlenet, "wow"),
    ]
    .map(|(platform, id)| GalaxyKey {
        platform,
        id: id.to_string(),
    });
    assert_eq!(keys, expected);
}

#[tokio::test]
async fn is_unavailable_without_a_user_folder() {
    let dir = temp_dir("playout-galaxy-");
    write_tree(dir.path(), [("common/x", "")]);
    let s = source(dir.path());
    assert!(!s.is_available(&settings()).await.unwrap());
    assert!(!s.is_available(&settings()).await.unwrap());
}

#[tokio::test]
async fn finds_covers_heroes_and_icons_by_suffix_for_a_steam_appid() {
    let dir = temp_dir("playout-galaxy-");
    fixture(dir.path());
    let s = source(dir.path());
    assert!(s.is_available(&settings()).await.unwrap());
    let found = s
        .lookup(
            &game(SourceId::Steam, "440"),
            &ArtIds {
                steam_app_id: Some(440),
                ..Default::default()
            },
            &[ArtKind::Cover, ArtKind::Hero, ArtKind::Icon, ArtKind::Logo],
        )
        .await
        .unwrap();
    assert!(found[&ArtKind::Cover][0].source == ArtSourceId::GalaxyCache);
    assert_path!(
        found,
        ArtKind::Cover,
        dir.path()
            .join("123456")
            .join("steam")
            .join("440")
            .join(format!("{}_glx_vertical_cover.webp", sha()))
    );
    assert_size!(found, ArtKind::Cover, 342, 482);
    assert_size!(found, ArtKind::Hero, 1600, 650);
    assert_size!(found, ArtKind::Icon, 112);
    assert!(!found.contains_key(&ArtKind::Logo));
}

#[tokio::test]
async fn keys_the_other_stores_by_their_own_ids_case_insensitively() {
    let dir = temp_dir("playout-galaxy-");
    fixture(dir.path());
    let s = source(dir.path());
    for (name, ids) in [
        (
            "epic",
            ArtIds {
                epic_app_name: Some("jasper".into()),
                ..Default::default()
            },
        ),
        (
            "ea",
            ArtIds {
                ea_offer_id: Some("OFB-EAST1000011".into()),
                ..Default::default()
            },
        ),
        (
            "xbox",
            ArtIds {
                xbox_title_id: Some("1015340672".into()),
                ..Default::default()
            },
        ),
        (
            "battlenet",
            ArtIds {
                battlenet_code: Some("wow".into()),
                ..Default::default()
            },
        ),
    ] {
        let found = s
            .lookup(&game(SourceId::Manual, "x"), &ids, &[ArtKind::Cover])
            .await
            .unwrap();
        assert_eq!(
            found.get(&ArtKind::Cover).map(|l| l.len()),
            Some(1),
            "{name}"
        );
    }
    let store_id = ArtIds {
        xbox_store_id: Some("9NBLGGH4R315".into()),
        ..Default::default()
    };
    assert!(s
        .lookup(&game(SourceId::Xbox, "x"), &store_id, &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn rejects_a_file_whose_real_size_fails_the_kind_a_landscape_vertical_cover() {
    let dir = temp_dir("playout-galaxy-");
    fixture(dir.path());
    let ids = ArtIds {
        gog_product_id: Some("1207659039".into()),
        ..Default::default()
    };
    assert!(source(dir.path())
        .lookup(&game(SourceId::Gog, "1207659039"), &ids, &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn lists_the_ids_of_a_platform_for_the_probe() {
    let dir = temp_dir("playout-galaxy-");
    fixture(dir.path());
    let s = source(dir.path());
    assert_eq!(s.cached_ids(GalaxyPlatform::Steam).await, ["440"]);
    assert_eq!(s.cached_ids(GalaxyPlatform::Epic).await, ["jasper"]);
}
