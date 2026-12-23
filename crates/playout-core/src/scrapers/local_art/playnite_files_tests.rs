// Port of src/main/scrapers/local-art/playnite-files.test.ts.
use std::path::Path;

use playout_shared::types::{ArtKind, SourceId};
use serde_json::json;

use super::playnite_files::{
    create_playnite_files_source, playnite_keys_of, PlayniteFilesOptions, PlayniteFilesSource,
    PLAYNITE_PLUGINS,
};
use super::test_support::{assert_path, assert_size, game, settings, temp_dir, write_tree};
use crate::logger::Logger;
use crate::scrapers::test_helpers::{jpeg_bytes, png_bytes};
use crate::scrapers::types::{ArtIds, ArtSourceId, LocalArtSource};

const GAME_A: &str = "0f1e2d3c-0000-4000-8000-000000000001";
const GAME_B: &str = "0f1e2d3c-0000-4000-8000-000000000002";
const GAME_C: &str = "0f1e2d3c-0000-4000-8000-000000000003";
const GAME_D: &str = "0f1e2d3c-0000-4000-8000-000000000004";

fn fixture(dir: &Path) {
    let record_a = json!({
        "Id": GAME_A,
        "GameId": "620",
        "PluginId": "CB91DFC9-B977-43BF-8E70-55F46E410FAB",
        "Name": "Portal 2",
        "CoverImage": format!("{GAME_A}\\cover.jpg"),
        "BackgroundImage": format!("{GAME_A}\\bg.jpg"),
        "Icon": format!("{GAME_A}\\icon.png")
    });
    let record_b = json!({
        "Id": GAME_B,
        "GameId": "OFB-EAST1000011",
        "PluginId": "85DD7072-2F20-4E76-A007-41035E390724",
        "Name": "EA game"
    });
    write_tree(
        dir,
        [
            (
                format!("library/games/{GAME_A}.json"),
                record_a.to_string().into_bytes(),
            ),
            (
                format!("library/games/{GAME_B}.json"),
                record_b.to_string().into_bytes(),
            ),
            (
                "library/games/broken.json".to_string(),
                b"{not json".to_vec(),
            ),
            (
                format!("library/files/{GAME_A}/cover.jpg"),
                jpeg_bytes(600, 900),
            ),
            (
                format!("library/files/{GAME_A}/bg.jpg"),
                jpeg_bytes(1920, 620),
            ),
            (
                format!("library/files/{GAME_A}/icon.png"),
                png_bytes(64, 64, None),
            ),
            (
                format!("library/files/{GAME_B}/some-cover.png"),
                png_bytes(600, 900, Some(false)),
            ),
            (
                format!("library/files/{GAME_B}/wide.jpg"),
                jpeg_bytes(1920, 1080),
            ),
        ],
    );
}

fn source(dir: &Path) -> PlayniteFilesSource {
    create_playnite_files_source(Some(PlayniteFilesOptions {
        playnite_dir: Some(dir.to_path_buf()),
        log: Some(Logger::silent()),
    }))
}

fn steam(id: i64) -> ArtIds {
    ArtIds {
        steam_app_id: Some(id),
        ..Default::default()
    }
}

#[test]
fn lists_every_store_id_under_its_playnite_plugin_guid_lower_cased() {
    let ids = ArtIds {
        steam_app_id: Some(620),
        ea_offer_id: Some("OFB-EAST1000011".into()),
        epic_app_name: Some("Jasper".into()),
        ..Default::default()
    };
    assert_eq!(
        playnite_keys_of(&ids),
        [
            format!("{}|620", PLAYNITE_PLUGINS.steam),
            format!("{}|jasper", PLAYNITE_PLUGINS.epic),
            format!("{}|ofb-east1000011", PLAYNITE_PLUGINS.ea),
        ]
    );
}

#[tokio::test]
async fn is_unavailable_without_a_playnite_library_folder() {
    let dir = temp_dir("playout-playnite-");
    let s = source(&dir.path().join("none"));
    assert!(!s.is_available(&settings()).await.unwrap());
}

#[tokio::test]
async fn finds_the_record_paths_by_store_id() {
    let dir = temp_dir("playout-playnite-");
    fixture(dir.path());
    let s = source(dir.path());
    assert!(s.is_available(&settings()).await.unwrap());
    let found = s
        .lookup(
            &game(SourceId::Steam, "620"),
            &steam(620),
            &[ArtKind::Cover, ArtKind::Hero, ArtKind::Icon, ArtKind::Logo],
        )
        .await
        .unwrap();
    assert!(found[&ArtKind::Cover][0].source == ArtSourceId::PlayniteFiles);
    let files = dir.path().join("library").join("files");
    assert_path!(found, ArtKind::Cover, files.join(GAME_A).join("cover.jpg"));
    assert_size!(found, ArtKind::Cover, 600);
    assert_size!(found, ArtKind::Hero, 1920, 620);
    assert_size!(found, ArtKind::Icon, 64);
    assert!(!found.contains_key(&ArtKind::Logo));
}

#[tokio::test]
async fn scans_the_game_folder_when_the_record_names_no_file() {
    let dir = temp_dir("playout-playnite-");
    fixture(dir.path());
    let ids = ArtIds {
        ea_offer_id: Some("ofb-east1000011".into()),
        ..Default::default()
    };
    let found = source(dir.path())
        .lookup(
            &game(SourceId::Ea, "x"),
            &ids,
            &[ArtKind::Cover, ArtKind::Hero],
        )
        .await
        .unwrap();
    let folder = dir.path().join("library").join("files").join(GAME_B);
    assert_path!(found, ArtKind::Cover, folder.join("some-cover.png"));
    assert_path!(found, ArtKind::Hero, folder.join("wide.jpg"));
}

#[tokio::test]
async fn answers_nothing_for_unknown_ids() {
    let dir = temp_dir("playout-playnite-");
    fixture(dir.path());
    let ids = ArtIds {
        gog_product_id: Some("1".into()),
        ..Default::default()
    };
    assert!(source(dir.path())
        .lookup(&game(SourceId::Gog, "1"), &ids, &[ArtKind::Cover])
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn never_answers_another_plugins_record_for_the_same_numeric_id() {
    let dir = temp_dir("playout-playnite-");
    // An itch.io game whose GameId is 2823, and no Steam record for appid 2823: the Steam game gets nothing.
    let itch = json!({
        "Id": GAME_C,
        "GameId": "2823",
        "PluginId": "00000001-EBB2-2EEC-ABCB-7C9F2E29DE4E",
        "Name": "An itch.io game"
    });
    let no_plugin = json!({ "Id": GAME_D, "GameId": "2823" });
    write_tree(
        dir.path(),
        [
            (
                format!("library/games/{GAME_C}.json"),
                itch.to_string().into_bytes(),
            ),
            (
                format!("library/files/{GAME_C}/cover.png"),
                png_bytes(600, 900, Some(false)),
            ),
            (
                "library/games/no-plugin.json".to_string(),
                no_plugin.to_string().into_bytes(),
            ),
        ],
    );
    assert!(source(dir.path())
        .lookup(
            &game(SourceId::Steam, "2823"),
            &steam(2823),
            &[ArtKind::Cover]
        )
        .await
        .unwrap()
        .is_empty());
}
